//! Automatically updatable views (Postgres' `view_query_is_auto_updatable`): INSERT, UPDATE
//! and DELETE on a simple view become the same statement on its base table, restricted by the
//! view's WHERE and, with WITH CHECK OPTION, checked against it.

use pgmem_catalog::{Catalog, Relation, ViewDef};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult};

const AGGREGATES: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "bool_and",
    "bool_or",
    "every",
    "string_agg",
    "array_agg",
    "json_agg",
    "jsonb_agg",
    "json_object_agg",
    "jsonb_object_agg",
    "stddev",
    "stddev_samp",
    "stddev_pop",
    "variance",
    "var_samp",
    "var_pop",
    "bit_and",
    "bit_or",
    "bit_xor",
    "corr",
    "covar_pop",
    "covar_samp",
    "regr_count",
    "regr_avgx",
    "regr_avgy",
    "regr_slope",
    "regr_intercept",
    "regr_r2",
    "regr_sxx",
    "regr_syy",
    "regr_sxy",
    "percentile_cont",
    "percentile_disc",
    "mode",
];

/// The columns of a view or of what it reads, by name, with the base table's column each is, if any.
pub type Columns = Vec<(String, Option<String>)>;

/// A simple view resolved to the table it writes.
#[derive(Clone, Debug)]
pub struct Updatable {
    /// The base table, schema-qualified.
    pub base: ir::ObjectName,
    /// The view reads `ONLY` the base table: writes leave out its inheritance children too.
    pub only: bool,
    /// The WHERE clauses of this view and the views below it, innermost first.
    pub filters: Vec<Condition>,
    /// Per view column, in order: (view column name, the base column it is, if any).
    pub columns: Columns,
}

/// The WHERE clause of a simple view.
#[derive(Clone, Debug)]
pub struct Condition {
    pub view: String,
    pub condition: ir::Expr,
    /// The FROM qualifier it is written against.
    pub qualifier: String,
    /// The columns it can name, with the base column each is, if any.
    pub columns: Columns,
    /// Whether a WITH CHECK OPTION applies it to new rows.
    pub checked: bool,
}

fn contains_call(e: &ir::Expr, window: bool) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if let ir::Expr::Function(f) = x {
            let is_window = f.over.is_some();
            if (window && is_window) || (!window && !is_window && AGGREGATES.contains(&f.name.base())) {
                found = true;
            }
        }
    });
    found
}

/// Why the view is not automatically updatable (Postgres' DETAIL), or None.
pub fn not_updatable_reason(v: &ViewDef) -> Option<&'static str> {
    let q = &v.query;
    let ir::SetExpr::Select(sel) = &q.body else {
        if matches!(q.body, ir::SetExpr::Values(_)) {
            return Some("Views that do not select from a single table or view are not automatically updatable.");
        }
        return Some("Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable.");
    };
    if q.with.is_some() {
        return Some("Views containing WITH are not automatically updatable.");
    }
    if sel.distinct != ir::Distinct::All {
        return Some("Views containing DISTINCT are not automatically updatable.");
    }
    if sel.has_group_by() {
        return Some("Views containing GROUP BY are not automatically updatable.");
    }
    if sel.having.is_some() {
        return Some("Views containing HAVING are not automatically updatable.");
    }
    if q.limit.is_some() || q.offset.is_some() {
        return Some("Views containing LIMIT or OFFSET are not automatically updatable.");
    }
    let exprs = || {
        sel.projection.iter().filter_map(|p| match p {
            ir::SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        })
    };
    if exprs().any(|e| contains_call(e, false)) {
        return Some("Views that return aggregate functions are not automatically updatable.");
    }
    if exprs().any(|e| contains_call(e, true)) {
        return Some("Views that return window functions are not automatically updatable.");
    }
    match sel.from.as_slice() {
        [ir::TableRef::Table { sample: None, .. }] => None,
        [ir::TableRef::Table { .. }] => Some("Views containing TABLESAMPLE are not automatically updatable."),
        _ => Some("Views that do not select from a single table or view are not automatically updatable."),
    }
}

/// The view's check option: `Some(true)` CASCADED, `Some(false)` LOCAL, None without one.
pub fn check_mode(v: &ViewDef) -> Option<bool> {
    v.reloptions.iter().find_map(|o| match o.strip_prefix("check_option=") {
        Some("cascaded") => Some(true),
        Some(_) => Some(false),
        None => None,
    })
}

/// Whether the view runs with its caller's privileges (`security_invoker`) rather than its owner's.
pub fn security_invoker(v: &ViewDef) -> bool {
    v.reloptions.iter().any(|o| o.strip_prefix("security_invoker=").and_then(crate::reloptions::parse_bool) == Some(true))
}

/// Whether the view keeps the conditions of the query that reads it from its rows (`security_barrier`).
pub fn security_barrier(v: &ViewDef) -> bool {
    crate::reloptions::bool_option(&v.reloptions, "security_barrier")
}

/// `names` plus, for each view among them that is `security_invoker`, the relations its query
/// reads (schema-qualified, recursively): what the caller needs privileges on.
pub fn with_invoker_reads(catalog: &Catalog, names: Vec<ir::ObjectName>) -> Vec<ir::ObjectName> {
    let mut out = Vec::new();
    for name in names {
        out.push(name.clone());
        let Ok(Some(Relation::View(v))) = catalog.find_relation(&name) else { continue };
        if !security_invoker(&v) {
            continue;
        }
        let inner = pgmem_types::context::with_search_path(&v.search_path, || {
            let reads = referenced_relations(&v.query);
            let qualified: Vec<ir::ObjectName> = reads
                .iter()
                .filter_map(|n| match catalog.find_relation(n) {
                    Ok(Some(r)) => Some(ir::ObjectName(vec![r.schema().to_owned(), r.name().to_owned()])),
                    _ => None,
                })
                .collect();
            qualified
        });
        out.extend(with_invoker_reads(catalog, inner));
    }
    out
}

/// Postgres' error for WITH CHECK OPTION on a view that is not automatically updatable.
pub fn check_option_allowed(catalog: &Catalog, v: &ViewDef) -> SqlResult<()> {
    let reason = match resolve(catalog, v)? {
        Err(reason) => reason,
        Ok(u) if u.columns.iter().all(|(_, base)| base.is_none()) => {
            "Views that have no updatable columns are not automatically updatable."
        }
        Ok(_) => return Ok(()),
    };
    Err(SqlError::feature_not_supported("WITH CHECK OPTION is supported only on automatically updatable views").with_hint(reason))
}

/// Resolves `v` to its base table, or the reason it cannot be written.
pub fn resolve(catalog: &Catalog, v: &ViewDef) -> SqlResult<Result<Updatable, &'static str>> {
    resolve_below(catalog, v, false)
}

/// [`resolve`] for a view below one whose CASCADED check option (`cascaded`) applies to it too.
fn resolve_below(catalog: &Catalog, v: &ViewDef, cascaded: bool) -> SqlResult<Result<Updatable, &'static str>> {
    // A view's check option reaches the views below it when CASCADED; a view below with one of
    // its own checks its condition either way.
    let mode = check_mode(v);
    let cascaded_here = cascaded || mode == Some(true);
    let checked = mode.is_some() || cascaded;
    if let Some(reason) = not_updatable_reason(v) {
        return Ok(Err(reason));
    }
    let ir::SetExpr::Select(sel) = &v.query.body else { return Ok(Err("")) };
    let [ir::TableRef::Table { name, alias, only, .. }] = sel.from.as_slice() else { return Ok(Err("")) };
    let qualifier = alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone());
    let rel = pgmem_types::context::with_search_path(&v.search_path, || catalog.find_relation(name))?;
    // The columns below this view, by name, and how to write them.
    let (base, only, mut below_columns, mut filters): (ir::ObjectName, _, Columns, _) = match rel {
        Some(Relation::Table(t)) => {
            let column =
                |c: &pgmem_catalog::ColumnDef| if c.dropped { (String::new(), None) } else { (c.name.clone(), Some(c.name.clone())) };
            let cols = t.columns.iter().map(column).collect();
            (ir::ObjectName(vec![t.schema.clone(), t.name.clone()]), *only, cols, Vec::new())
        }
        Some(Relation::View(inner)) => match resolve_below(catalog, &inner, cascaded_here)? {
            Ok(u) => (u.base, u.only, u.columns, u.filters),
            Err(reason) => return Ok(Err(reason)),
        },
        _ => return Ok(Err("Views that do not select from a single table or view are not automatically updatable.")),
    };
    // The names this view knows them by.
    match crate::stored_names::of_item(name, alias.as_ref().map_or(&[], |a| &a.columns)) {
        Some(names) => below_columns.iter_mut().enumerate().for_each(|(i, c)| c.0 = crate::stored_names::name_in(&names, i)),
        None => {
            below_columns.retain(|(n, _)| !n.is_empty());
            let aliases = alias.iter().flat_map(|a| &a.columns);
            below_columns.iter_mut().zip(aliases).for_each(|(c, a)| c.0.clone_from(a));
        }
    }
    let mut columns = Vec::new();
    for item in &sel.projection {
        match item {
            ir::SelectItem::Wildcard | ir::SelectItem::QualifiedWildcard(_) => {
                columns.extend(below_columns.iter().filter(|(n, _)| !crate::stored_names::is_unseen(n)).cloned());
            }
            ir::SelectItem::Expr { expr: ir::Expr::Column(parts), .. } => {
                let source = parts.last().cloned().unwrap_or_default();
                let target = below_columns.iter().find(|(n, _)| *n == source).and_then(|(_, b)| b.clone());
                columns.push((source, target));
            }
            ir::SelectItem::Expr { .. } | ir::SelectItem::FieldStar(_) => columns.push((String::new(), None)),
        }
    }
    // The view's own column names (a column list or aliases rename them).
    for (i, out) in v.columns.iter().enumerate() {
        if let Some(c) = columns.get_mut(i) {
            c.0.clone_from(out);
        }
    }
    if let Some(w) = &sel.selection {
        // The conditions of the views below it are checked before the view's own.
        filters.push(Condition { view: v.name.clone(), condition: w.clone(), qualifier, columns: below_columns, checked });
    }
    Ok(Ok(Updatable { base, only, filters, columns }))
}

/// What a view's query reads: relations as written (resolve them with the view's search
/// path) and fields of composite columns.
#[derive(Default)]
pub struct Refs {
    pub relations: Vec<ir::ObjectName>,
    /// `(column).field` selections as (column, field); `(column).*` reads field `*`.
    pub fields: Vec<(String, String)>,
}

/// The relations a view's query reads: FROM items, joins, subqueries and the bodies of its
/// WITH queries, minus the CTE names.
pub fn referenced_relations(q: &ir::Query) -> Vec<ir::ObjectName> {
    references(q).relations
}

pub fn references(q: &ir::Query) -> Refs {
    let mut out = Refs::default();
    collect_query(q, &[], &mut out);
    out
}

fn collect_query(q: &ir::Query, ctes: &[String], out: &mut Refs) {
    let mut scope: Vec<String> = ctes.to_vec();
    if let Some(w) = &q.with {
        for c in &w.ctes {
            scope.push(c.name.clone());
            collect_query(&c.query, &scope, out);
        }
    }
    collect_set(&q.body, &scope, out);
    for o in &q.order_by {
        collect_expr(&o.expr, &scope, out);
    }
}

fn collect_set(s: &ir::SetExpr, ctes: &[String], out: &mut Refs) {
    match s {
        ir::SetExpr::Select(sel) => {
            for t in &sel.from {
                collect_ref(t, ctes, out);
            }
            for p in &sel.projection {
                match p {
                    ir::SelectItem::Expr { expr, .. } => collect_expr(expr, ctes, out),
                    ir::SelectItem::FieldStar(expr) => {
                        if let ir::Expr::Column(parts) = expr {
                            out.fields.extend(parts.last().map(|c| (c.clone(), "*".to_owned())));
                        }
                        collect_expr(expr, ctes, out);
                    }
                    ir::SelectItem::Wildcard | ir::SelectItem::QualifiedWildcard(_) => {}
                }
            }
            for e in sel.selection.iter().chain(sel.having.iter()).chain(sel.group_by.iter()) {
                collect_expr(e, ctes, out);
            }
        }
        ir::SetExpr::Values(rows) => rows.iter().flatten().for_each(|e| collect_expr(e, ctes, out)),
        ir::SetExpr::SetOp { left, right, .. } => {
            collect_set(left, ctes, out);
            collect_set(right, ctes, out);
        }
        ir::SetExpr::Query(q) => collect_query(q, ctes, out),
        ir::SetExpr::Dml(_) => {}
    }
}

fn collect_ref(t: &ir::TableRef, ctes: &[String], out: &mut Refs) {
    match t {
        ir::TableRef::Table { name, .. } => {
            if !(name.0.len() == 1 && ctes.iter().any(|c| c == name.base())) && !out.relations.contains(name) {
                out.relations.push(name.clone());
            }
        }
        ir::TableRef::Subquery { query, .. } => collect_query(query, ctes, out),
        ir::TableRef::Join { left, right, constraint, .. } => {
            collect_ref(left, ctes, out);
            collect_ref(right, ctes, out);
            if let ir::JoinConstraint::On(e) = constraint {
                collect_expr(e, ctes, out);
            }
        }
        ir::TableRef::Function { .. } => {}
    }
}

fn collect_expr(e: &ir::Expr, ctes: &[String], out: &mut Refs) {
    let mut queries: Vec<ir::Query> = Vec::new();
    e.walk(&mut |x| match x {
        ir::Expr::Subquery(q) | ir::Expr::ArraySubquery(q) => queries.push((**q).clone()),
        ir::Expr::Exists { query, .. } | ir::Expr::InSubquery { query, .. } => queries.push((**query).clone()),
        ir::Expr::FieldAccess { expr, field } => {
            if let ir::Expr::Column(parts) = &**expr {
                out.fields.extend(parts.last().map(|c| (c.clone(), field.clone())));
            }
        }
        _ => {}
    });
    for q in &queries {
        collect_query(q, ctes, out);
    }
}
