//! Table inheritance (`tablecmds.c` `MergeAttributes`, `ATExecAddInherit`, the recursing
//! ALTER TABLE actions): children created with `INHERITS` take their parents' columns, CHECK
//! and NOT NULL constraints and defaults; scans, UPDATE, DELETE, TRUNCATE and most ALTER TABLE
//! actions on a parent include its children unless `ONLY` is given. INSERT never routes, and
//! indexes, unique keys and foreign keys are not inherited.

use crate::bind::{Binder, Ctx};
use crate::eval::StatementState;
use crate::plan::Row;
use crate::session::{Notice, QueryResult, SessionEnv};
use crate::stored_names;
use crate::triggers::{Event, routed};
use pgmem_catalog::{Catalog, ColumnDef, Constraint, ConstraintKind, Inherited, Oid, QualName, Relation, TableDef, TriggerTiming, ViewDef};
use pgmem_ir::{self as ir, AlterTableAction as A};
use pgmem_storage::{RowId, Txn};
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::sync::Arc;

/// What CREATE TABLE ... INHERITS records besides the table itself.
#[derive(Default)]
pub struct InheritPlan {
    pub parents: Vec<Oid>,
    /// (slot, inheritance) of the columns and of their NOT NULL constraints.
    pub columns: Vec<(usize, Inherited)>,
    pub not_nulls: Vec<(usize, Inherited)>,
    /// CHECK constraints by name.
    pub constraints: Vec<(String, Inherited)>,
    /// CHECK constraints declared NO INHERIT, by name.
    pub no_inherit: Vec<String>,
}

fn table_def_error(msg: impl Into<String>) -> SqlError {
    SqlError::new(code::INVALID_TABLE_DEFINITION, msg)
}

fn mismatch(msg: impl Into<String>) -> SqlError {
    SqlError::new(code::DATATYPE_MISMATCH, msg)
}

/// A NO INHERIT CHECK merging with an inherited one of the same name (`MergeWithExistingConstraint`).
fn conflicts_with_inherited(name: &str, table: &str) -> SqlError {
    SqlError::new(
        code::INVALID_OBJECT_DEFINITION,
        format!("constraint \"{name}\" conflicts with inherited constraint on relation \"{table}\""),
    )
}

/// An inherited CHECK merging with a NO INHERIT one of the same name.
fn conflicts_with_non_inherited(name: &str, what: &str, table: &str) -> SqlError {
    SqlError::new(
        code::INVALID_OBJECT_DEFINITION,
        format!("constraint \"{name}\" conflicts with non-inherited constraint on {what} \"{table}\""),
    )
}

/// A valid CHECK merging with an inherited NOT VALID one.
fn conflicts_with_not_valid(name: &str, what: &str, table: &str) -> SqlError {
    SqlError::new(
        code::INVALID_OBJECT_DEFINITION,
        format!("constraint \"{name}\" conflicts with NOT VALID constraint on {what} \"{table}\""),
    )
}

/// `StoreRelCheck`: partitioned tables take no NO INHERIT CHECK constraints.
pub(crate) fn no_inherit_on_partitioned(table: &str) -> SqlError {
    SqlError::new(code::INVALID_TABLE_DEFINITION, format!("cannot add NO INHERIT constraint to partitioned table \"{table}\""))
}

fn type_text(catalog: &Catalog, c: &ColumnDef) -> String {
    crate::funcs::catalog::format_type(c.ty.oid(), c.typmod, catalog).unwrap_or_else(|| c.ty.to_string())
}

fn collation_text(catalog: &Catalog, c: &ColumnDef) -> String {
    let name = c.collation.and_then(|oid| crate::collation::names(catalog, oid)).map_or_else(|| "default".to_owned(), |(_, n)| n);
    format!("\"{name}\"")
}

fn is_temp(t: &TableDef) -> bool {
    t.schema.starts_with("pg_temp")
}

/// The name of a column's NOT NULL constraint.
pub(crate) fn not_null_name(table: &TableDef, c: &ColumnDef) -> String {
    table.not_null_name(c)
}

fn check_expr(c: &Constraint) -> Option<&ir::Expr> {
    match &c.kind {
        ConstraintKind::Check { expr } => Some(expr),
        _ => None,
    }
}

/// The CHECK constraints of `parent` its children inherit.
fn inheritable_checks<'a>(catalog: &'a Catalog, parent: &'a TableDef) -> impl Iterator<Item = &'a Constraint> {
    parent.constraints.iter().filter(|c| check_expr(c).is_some() && !catalog.is_no_inherit(c.oid))
}

// ---------------------------------------------------------------------------------------------
// CREATE TABLE ... INHERITS

/// The parents named in `INHERITS (...)`, with Postgres' checks.
fn resolve_parents(catalog: &Catalog, ct: &ir::CreateTable) -> SqlResult<Vec<Arc<TableDef>>> {
    let mut parents: Vec<Arc<TableDef>> = Vec::new();
    for name in &ct.options.inherits {
        let t = match catalog.lookup_relation(name)? {
            Some(Relation::Table(t)) if t.matview.is_none() => t,
            Some(r) => {
                return Err(SqlError::new(
                    code::WRONG_OBJECT_TYPE,
                    format!("inherited relation \"{}\" is not a table or foreign table", r.name()),
                ));
            }
            None => return Err(catalog.missing_relation(name)),
        };
        let wrong = |what: &str| SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot inherit from {what} \"{}\"", t.name));
        if catalog.is_partitioned(t.oid) {
            return Err(wrong("partitioned table"));
        }
        if catalog.partition_of(t.oid).is_some() {
            return Err(wrong("partition"));
        }
        if is_temp(&t) && !ct.temporary {
            return Err(wrong("temporary relation"));
        }
        if parents.iter().any(|p| p.oid == t.oid) {
            return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{}\" would be inherited from more than once", t.name)));
        }
        parents.push(t);
    }
    if ct.options.partition_by.is_some() {
        return Err(SqlError::new(code::INVALID_OBJECT_DEFINITION, "cannot create partitioned table as inheritance child"));
    }
    Ok(parents)
}

/// A column gathered from the parents.
struct InhCol {
    col: ColumnDef,
    count: i16,
    not_nulls: i16,
    default_conflict: bool,
    /// The parents' generation expressions differ (a local one settles it).
    generation_conflict: bool,
    local: bool,
    local_not_null: bool,
}

fn add_parent_column(
    catalog: &Catalog,
    parent: &TableDef,
    pc: &ColumnDef,
    inh: &mut Vec<InhCol>,
    notices: &mut Vec<Notice>,
) -> SqlResult<()> {
    let inheritable_nn = pc.not_null && !pc.not_null_no_inherit;
    let Some(e) = inh.iter_mut().find(|e| e.col.name == pc.name) else {
        let mut col = ColumnDef { ndims: 0, ..pc.clone() };
        if col.identity.take().is_some() {
            col.default = None;
        }
        col.missing = Value::Null;
        col.stattarget = None;
        col.not_null = inheritable_nn;
        col.not_null_no_inherit = false;
        col.not_null_validated = true;
        col.not_null_name = inheritable_nn.then(|| not_null_name(parent, pc));
        inh.push(InhCol {
            col,
            count: 1,
            not_nulls: i16::from(inheritable_nn),
            default_conflict: false,
            generation_conflict: false,
            local: false,
            local_not_null: false,
        });
        return Ok(());
    };
    notices.push(notice(format!("merging multiple inherited definitions of column \"{}\"", pc.name)));
    if e.col.ty != pc.ty || e.col.typmod != pc.typmod {
        return Err(mismatch(format!("inherited column \"{}\" has a type conflict", pc.name)).with_detail(format!(
            "{} versus {}",
            type_text(catalog, &e.col),
            type_text(catalog, pc)
        )));
    }
    if e.col.collation != pc.collation {
        return Err(SqlError::new(code::COLLATION_MISMATCH, format!("inherited column \"{}\" has a collation conflict", pc.name))
            .with_detail(format!("{} versus {}", collation_text(catalog, &e.col), collation_text(catalog, pc))));
    }
    let kind = |c: &ColumnDef| c.generated.is_some().then_some(c.generated_kind);
    if kind(&e.col) != kind(pc) {
        return Err(mismatch(format!("inherited column \"{}\" has a generation conflict", pc.name)));
    }
    e.generation_conflict |= e.col.generated != pc.generated;
    e.count += 1;
    if inheritable_nn {
        e.not_nulls += 1;
        if !e.col.not_null {
            e.col.not_null = true;
            e.col.not_null_name = Some(not_null_name(parent, pc));
        }
    }
    let pdefault = if pc.identity.is_some() { None } else { pc.default.clone() };
    match (&e.col.default, pdefault) {
        (None, d) => e.col.default = d,
        (Some(a), Some(b)) if *a != b => e.default_conflict = true,
        _ => {}
    }
    Ok(())
}

/// `parent`'s column and `child`'s column of the same name must both be generated, the same way,
/// or neither (`MergeAttributesIntoExisting`).
pub(crate) fn check_generated_match(child: &ColumnDef, parent: &ColumnDef) -> SqlResult<()> {
    match (&parent.generated, &child.generated) {
        (Some(_), None) => Err(mismatch(format!("column \"{}\" in child table must be a generated column", parent.name))),
        (None, Some(_)) => Err(mismatch(format!("column \"{}\" in child table must not be a generated column", parent.name))),
        (Some(_), Some(_)) if parent.generated_kind != child.generated_kind => {
            Err(mismatch(different_kind(child)).with_detail(kinds(child, parent)))
        }
        _ => Ok(()),
    }
}

fn different_kind(child: &ColumnDef) -> String {
    format!("column \"{}\" inherits from generated column of different kind", child.name)
}

fn kinds(child: &ColumnDef, parent: &ColumnDef) -> String {
    let kind = |c: &ColumnDef| if c.generated_kind == ir::GeneratedKind::Virtual { "VIRTUAL" } else { "STORED" };
    format!("Parent column is {}, child column is {}.", kind(parent), kind(child))
}

/// Merges a locally declared column into the inherited one of the same name.
fn merge_local_column(catalog: &Catalog, e: &mut InhCol, local: ColumnDef) -> SqlResult<()> {
    if e.col.ty != local.ty || e.col.typmod != local.typmod {
        return Err(mismatch(format!("column \"{}\" has a type conflict", local.name)).with_detail(format!(
            "{} versus {}",
            type_text(catalog, &e.col),
            type_text(catalog, &local)
        )));
    }
    if local.collation.is_some() && e.col.collation != local.collation {
        return Err(SqlError::new(code::COLLATION_MISMATCH, format!("column \"{}\" has a collation conflict", local.name))
            .with_detail(format!("{} versus {}", collation_text(catalog, &e.col), collation_text(catalog, &local))));
    }
    e.local = true;
    if local.not_null {
        if local.not_null_no_inherit && e.not_nulls > 0 {
            return Err(mismatch(format!("cannot define not-null constraint with NO INHERIT on column \"{}\"", local.name))
                .with_detail("The column has an inherited not-null constraint."));
        }
        e.local_not_null = true;
        e.col.not_null = true;
        // A locally declared NOT NULL constraint names the child's constraint (its explicit
        // name, or the child table's default name when unnamed).
        e.col.not_null_name.clone_from(&local.not_null_name);
        e.col.not_null_no_inherit = local.not_null_no_inherit;
    }
    let invalid = |msg: String| SqlError::new(code::INVALID_COLUMN_DEFINITION, msg);
    match (&e.col.generated, &local.generated) {
        (Some(_), None) if local.identity.is_some() => {
            return Err(invalid(format!("column \"{}\" inherits from generated column but specifies identity", local.name)));
        }
        (Some(_), None) if local.default.is_some() => {
            return Err(invalid(format!("column \"{}\" inherits from generated column but specifies default", local.name)));
        }
        (None, Some(_)) => {
            return Err(invalid(format!("child column \"{}\" specifies generation expression", local.name))
                .with_hint("A child table column cannot be generated unless its parent column is."));
        }
        (Some(_), Some(_)) if e.col.generated_kind != local.generated_kind => {
            return Err(invalid(different_kind(&local)).with_detail(kinds(&local, &e.col)));
        }
        _ => {}
    }
    if local.default.is_some() {
        e.col.default = local.default;
        e.default_conflict = false;
    }
    if local.generated.is_some() {
        e.col.generated = local.generated;
        e.generation_conflict = false;
    }
    if local.identity.is_some() {
        e.col.identity = local.identity;
    }
    Ok(())
}

/// The parents' CHECK constraints, merged by name.
fn inherit_checks(catalog: &Catalog, parents: &[Arc<TableDef>], table: &mut TableDef, plan: &mut InheritPlan) -> SqlResult<()> {
    for p in parents {
        for c in inheritable_checks(catalog, p) {
            if let Some(existing) = table.constraints.iter().find(|x| x.name == c.name) {
                if check_expr(existing) != check_expr(c) {
                    return Err(SqlError::new(
                        code::DUPLICATE_OBJECT,
                        format!("check constraint name \"{}\" appears multiple times but with different expressions", c.name),
                    ));
                }
                if let Some((_, inh)) = plan.constraints.iter_mut().find(|(n, _)| *n == c.name) {
                    inh.count += 1;
                }
                continue;
            }
            let mut copy = c.clone();
            copy.oid = 0;
            // MergeAttributes copies a parent's NOT VALID check as validated.
            copy.validated = true;
            table.constraints.push(copy);
            plan.constraints.push((c.name.clone(), Inherited::FROM_PARENT));
        }
    }
    Ok(())
}

/// `CREATE TABLE ... INHERITS`: puts the parents' columns first (merged with same-named local
/// columns, which Postgres reports in NOTICEs), then the remaining local columns, and copies the
/// parents' inheritable CHECK constraints.
pub(crate) fn merge_columns(b: &Binder, ct: &ir::CreateTable, table: &mut TableDef, state: &StatementState) -> SqlResult<InheritPlan> {
    let catalog = b.catalog;
    let parents = resolve_parents(catalog, ct)?;
    let mut plan = InheritPlan { parents: parents.iter().map(|p| p.oid).collect(), ..Default::default() };
    let mut inh: Vec<InhCol> = Vec::new();
    for p in &parents {
        for (_, pc) in p.live_columns() {
            add_parent_column(catalog, p, pc, &mut inh, &mut state.notices.borrow_mut())?;
        }
    }
    let inherited = inh.len();
    let mut appended = Vec::new();
    for (i, local) in std::mem::take(&mut table.columns).into_iter().enumerate() {
        let Some(pos) = inh[..inherited].iter().position(|e| e.col.name == local.name) else {
            appended.push(local);
            continue;
        };
        let message = if pos == i {
            format!("merging column \"{}\" with inherited definition", local.name)
        } else {
            format!(
                "moving and merging column \"{}\" with inherited definition\nUser-specified column moved to the position of the inherited column.",
                local.name
            )
        };
        state.notices.borrow_mut().push(notice(message));
        merge_local_column(catalog, &mut inh[pos], local)?;
    }
    for (slot, e) in inh.into_iter().enumerate() {
        if e.generation_conflict {
            return Err(SqlError::new(
                code::INVALID_COLUMN_DEFINITION,
                format!("column \"{}\" inherits conflicting generation expressions", e.col.name),
            )
            .with_hint("To resolve the conflict, specify a generation expression explicitly."));
        }
        if e.default_conflict {
            return Err(SqlError::new(
                code::INVALID_COLUMN_DEFINITION,
                format!("column \"{}\" inherits conflicting default values", e.col.name),
            )
            .with_hint("To resolve the conflict, specify a default explicitly."));
        }
        plan.columns.push((slot, Inherited { count: e.count, local: e.local }));
        if e.not_nulls > 0 {
            plan.not_nulls.push((slot, Inherited { count: e.not_nulls, local: e.local_not_null }));
        }
        table.columns.push(e.col);
    }
    table.columns.extend(appended);
    inherit_checks(catalog, &parents, table, &mut plan)?;
    Ok(plan)
}

/// A local CHECK constraint named like an inherited one: merged when the expressions match
/// (returns true), an error otherwise (also when the local one is NO INHERIT).
pub(crate) fn merge_local_check(
    catalog: &Catalog,
    table: &TableDef,
    plan: &mut InheritPlan,
    name: Option<&str>,
    kind: &ir::TableConstraintKind,
    no_inherit: bool,
    state: &StatementState,
) -> SqlResult<bool> {
    let (Some(name), ir::TableConstraintKind::Check(expr)) = (name, kind) else { return Ok(false) };
    let Some((_, inh)) = plan.constraints.iter_mut().find(|(n, _)| n == name) else { return Ok(false) };
    let expr = crate::usertypes::qualify_shared_in_expr(expr, table, catalog);
    if table.constraints.iter().find(|c| c.name == name).and_then(check_expr) != Some(&expr) {
        return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("constraint \"{name}\" for relation \"{}\" already exists", table.name)));
    }
    if no_inherit {
        return Err(conflicts_with_inherited(name, &table.name));
    }
    inh.local = true;
    state.notices.borrow_mut().push(notice(format!("merging constraint \"{name}\" with inherited definition")));
    Ok(true)
}

/// Records a created table's inheritance state; returns the plan's NOTICEs.
pub(crate) fn apply_plan(cat: &mut Catalog, oid: Oid, plan: InheritPlan) {
    if !plan.parents.is_empty() {
        cat.set_inherit_parents(oid, plan.parents);
    }
    for (slot, v) in plan.columns {
        cat.set_column_inheritance(oid, slot, v);
    }
    for (slot, v) in plan.not_nulls {
        cat.set_not_null_inheritance(oid, slot, v);
    }
    let Some(table) = cat.table_by_oid(oid).cloned() else { return };
    let con_oid = |name: &str| table.constraints.iter().find(|c| c.name == name).map(|c| c.oid);
    for (name, v) in plan.constraints {
        if let Some(o) = con_oid(&name) {
            cat.set_constraint_inheritance(o, v);
        }
    }
    for name in plan.no_inherit {
        if let Some(o) = con_oid(&name) {
            cat.set_no_inherit(o, true);
        }
    }
}

fn notice(message: String) -> Notice {
    Notice { severity: "NOTICE", code: "00000", message }
}

// ---------------------------------------------------------------------------------------------
// Scans and DML

/// The rows of an inheritance parent and of every table below it, in the parent's layout:
/// (table, row id, row). None when the table has no children.
pub(crate) fn scan(txn: &Txn, table: Oid) -> Option<Vec<(Oid, RowId, Row)>> {
    let catalog = txn.catalog();
    let children = catalog.inherit_descendants(table);
    if children.is_empty() {
        return None;
    }
    let root = catalog.table_by_oid(table)?;
    let mut out: Vec<(Oid, RowId, Row)> = txn.scan(table).into_iter().map(|(id, r)| (table, id, r)).collect();
    txn.count_seq_scan(table, out.len());
    for child in children {
        txn.note_read(child.oid);
        let rows = txn.scan(child.oid);
        txn.count_seq_scan(child.oid, rows.len());
        for (id, mut row) in rows {
            crate::dml::pad(&mut row, &child);
            out.push((child.oid, id, crate::partition::remap(&row, &child, root)));
        }
    }
    Some(out)
}

/// What a statement that reaches inheritance children or partitions names: the table above them, or
/// an automatically updatable view of it.
pub(crate) struct Target {
    pub root: Arc<TableDef>,
    pub view: Option<ViewOf>,
}

/// A view that a statement writes a table through.
pub(crate) struct ViewOf {
    pub view: Arc<ViewDef>,
    /// The base column of each of its columns.
    columns: crate::views::Columns,
    /// It reads `ONLY` the table.
    pub only: bool,
}

impl Target {
    /// `name`, when it is a table or an automatically updatable view.
    pub(crate) fn of(catalog: &Catalog, name: &ir::ObjectName) -> Option<Target> {
        match catalog.find_relation(name).ok()?? {
            Relation::Table(root) => Some(Target { root, view: None }),
            Relation::View(view) => {
                let u = crate::views::resolve(catalog, &view).ok()?.ok()?;
                let Relation::Table(root) = catalog.find_relation(&u.base).ok()?? else { return None };
                Some(Target { root, view: Some(ViewOf { view, columns: u.columns, only: u.only }) })
            }
            _ => None,
        }
    }

    /// Whether an UPDATE / DELETE leaves out the tables below the root; `only`: it says ONLY. As in Postgres,
    /// ONLY before a view's name changes nothing: the view's own FROM says whether it includes them.
    pub(crate) fn only(&self, only: bool) -> bool {
        self.view.as_ref().map_or(only, |v| v.only)
    }

    /// The parent's column a target column names.
    pub(crate) fn base_column<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        match &self.view {
            Some(v) => v.columns.iter().find(|(n, _)| n == name)?.1.as_deref(),
            None => Some(name),
        }
    }

    /// The columns of the parent that `*` stands for in the statement that names it as `name`, as it calls them.
    /// None for a view, which shows the same columns of every child.
    fn star(&self, name: &ir::ObjectName) -> Option<Vec<String>> {
        if self.view.is_some() {
            return None;
        }
        let names = name.stored_columns();
        let called = |(slot, c): (usize, &ColumnDef)| names.map_or_else(|| c.name.clone(), |n| stored_names::name_in(n, slot));
        Some(self.root.live_columns().map(called).filter(|n| !stored_names::is_unseen(n)).collect())
    }
}

/// The inheritance parent (or view of one) an UPDATE / DELETE targets, if it has children the
/// statement reaches.
pub(crate) fn target(catalog: &Catalog, name: &ir::ObjectName, only: bool) -> Option<Target> {
    let target = Target::of(catalog, name)?;
    (!target.only(only) && !catalog.inherit_children(target.root.oid).is_empty()).then_some(target)
}

/// `SET column = DEFAULT` on a table below the target's root means the root's default: `assignments` with
/// it written out where `child`'s own differs. Through a view it is the view's, whatever the table.
pub(crate) fn root_defaults(assignments: &mut [ir::Assignment], target: &Target, child: &TableDef) {
    if target.view.is_some() {
        return;
    }
    let root = &target.root;
    for a in assignments {
        let values: Vec<&mut ir::Expr> = match (&mut a.value, a.columns.len()) {
            (ir::Expr::Row(items), n) if n > 1 => items.iter_mut().collect(),
            (value, _) => vec![value],
        };
        for (target, value) in a.columns.iter().zip(values) {
            let [column] = target.as_slice() else { continue };
            if !matches!(value, ir::Expr::Default) {
                continue;
            }
            let (Some(r), Some(c)) = (root.column(column), child.column(column)) else { continue };
            if r.default != c.default && r.generated.is_none() && r.identity.is_none() {
                *value = r.default.clone().unwrap_or(ir::Expr::Literal(ir::Literal::Null));
            }
        }
    }
}

/// RETURNING items for a child: `*` stands for the parent's columns `star`.
fn returning_for(items: &[ir::SelectItem], star: Option<&[String]>, alias: &str) -> Vec<ir::SelectItem> {
    let Some(star) = star else { return items.to_vec() };
    let columns = || {
        star.iter()
            .map(|c| ir::SelectItem::Expr { expr: ir::Expr::Column(vec![alias.to_owned(), c.clone()]), alias: None })
            .collect::<Vec<_>>()
    };
    items
        .iter()
        .flat_map(|i| match i {
            ir::SelectItem::Wildcard => columns(),
            ir::SelectItem::QualifiedWildcard(n) if n.0.len() == 1 && n.base() == alias => columns(),
            other => vec![other.clone()],
        })
        .collect()
}

/// The parent and its descendants, the tables an UPDATE / DELETE runs on.
fn targets(txn: &Txn, root: &Arc<TableDef>) -> Vec<Arc<TableDef>> {
    let mut out = vec![Arc::clone(root)];
    out.extend(txn.catalog().inherit_descendants(root.oid));
    out
}

/// UPDATE of an inheritance parent or a view of it: runs on the parent and on each table below
/// it, firing statement-level triggers of the parent only.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_update(
    u: &ir::Update,
    target: &Target,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let root = &target.root;
    let mut plan = crate::bind::bind_update(binder, u, ctx)?;
    crate::fold::update(&mut plan, &crate::eval::EvalCtx::new(txn, params, env, state))?;
    let columns = plan.returning_cols;
    let alias = u.alias.clone().unwrap_or_else(|| u.table.base().to_owned());
    let star = target.star(&u.table);
    let set_columns: Vec<String> =
        u.assignments.iter().flat_map(|a| a.columns.iter().filter_map(|c| target.base_column(c.first()?).map(str::to_owned))).collect();
    crate::triggers::root_statement(txn, root, Event::Update, TriggerTiming::Before, Some(&set_columns), env, state)?;
    let results = crate::after_triggers::on_leaves(state, root, || {
        let mut results = Vec::new();
        for t in targets(txn, root) {
            let mut tu = u.clone();
            tu.alias = Some(alias.clone());
            tu.returning = returning_for(&u.returning, star.as_deref(), &alias);
            root_defaults(&mut tu.assignments, target, &t);
            // The rows of every table below the parent take the parent's policies.
            results.push(binder.with_policy_root(root, || {
                routed(state, t.oid, || {
                    let plan = crate::bind::dml::bind_update_on(binder, &tu, ctx, Some(&t))?;
                    let r = crate::dml::exec_update(&plan, txn, params, env, state)?;
                    Ok(crate::statement::dml_result(format!("UPDATE {}", r.count), plan.returning_cols, r))
                })
            })?);
        }
        Ok(results)
    })?;
    crate::triggers::root_statement(txn, root, Event::Update, TriggerTiming::After, Some(&set_columns), env, state)?;
    Ok(crate::partition::combine(results, "UPDATE", columns))
}

/// DELETE from an inheritance parent or a view of it: runs on the parent and on each table
/// below it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_delete(
    d: &ir::Delete,
    target: &Target,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let root = &target.root;
    let mut plan = crate::bind::bind_delete(binder, d, ctx)?;
    crate::fold::delete(&mut plan, &crate::eval::EvalCtx::new(txn, params, env, state))?;
    let columns = plan.returning_cols;
    let alias = d.alias.clone().unwrap_or_else(|| d.table.base().to_owned());
    let star = target.star(&d.table);
    crate::triggers::root_statement(txn, root, Event::Delete, TriggerTiming::Before, None, env, state)?;
    let results = crate::after_triggers::on_leaves(state, root, || {
        let mut results = Vec::new();
        for t in targets(txn, root) {
            let mut td = d.clone();
            td.alias = Some(alias.clone());
            td.returning = returning_for(&d.returning, star.as_deref(), &alias);
            // The rows of every table below the parent take the parent's policies.
            results.push(binder.with_policy_root(root, || {
                routed(state, t.oid, || {
                    let plan = crate::bind::dml::bind_delete_on(binder, &td, ctx, Some(&t))?;
                    let r = crate::dml::exec_delete(&plan, txn, params, env, state)?;
                    Ok(crate::statement::dml_result(format!("DELETE {}", r.count), plan.returning_cols, r))
                })
            })?);
        }
        Ok(results)
    })?;
    crate::triggers::root_statement(txn, root, Event::Delete, TriggerTiming::After, None, env, state)?;
    Ok(crate::partition::combine(results, "DELETE", columns))
}

// ---------------------------------------------------------------------------------------------
// ALTER TABLE

/// One ALTER TABLE action on the named table and, unless `only`, on its inheritance children.
pub(crate) fn alter(
    txn: &mut Txn,
    current: &QualName,
    action: &A,
    only: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QualName> {
    let table = txn.catalog().table_q(current).cloned().ok_or_else(|| SqlError::undefined_table(&current.name))?;
    match action {
        A::Inherit(parent) => {
            add_parent(txn, &table, parent)?;
            return Ok(current.clone());
        }
        A::NoInherit(parent) => {
            remove_parent(txn, &table, parent)?;
            return Ok(current.clone());
        }
        A::OfType(ty) => {
            crate::typed_tables::alter_of(txn, &table, ty.as_ref())?;
            return Ok(current.clone());
        }
        _ => {}
    }
    if let A::AddConstraint(c) = action
        && let ir::TableConstraintKind::Check(expr) = &c.kind
    {
        if c.timing.no_inherit && txn.catalog().is_partitioned(table.oid) {
            return Err(no_inherit_on_partitioned(&table.name));
        }
        if merge_added_check(txn, &table, c.name.as_deref(), expr, c.timing.no_inherit, c.timing.not_valid, state)? {
            return Ok(current.clone());
        }
    }
    if matches!(action, A::AddColumn { .. }) && txn.catalog().partition_of(table.oid).is_some() {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot add column to a partition"));
    }
    if let A::AlterConstraint { name, .. } = action {
        crate::partition_fk::check_alter(txn.catalog(), &table, name)?;
        if only && !txn.catalog().partitions(table.oid).is_empty() {
            return Err(table_def_error("constraint must be altered in child tables too").with_hint("Do not specify the ONLY keyword."));
        }
    }
    if let A::AddColumn { column, .. } = action
        && !only
        && column.constraints.iter().any(|c| matches!(c.kind, ir::ColumnConstraintKind::Identity { .. }))
        && !txn.catalog().inherit_children(table.oid).is_empty()
    {
        return Err(table_def_error("cannot recursively add identity column to table that has child tables"));
    }
    if let A::AddColumn { if_not_exists: true, column } = action
        && table.column_index(&column.name).is_some()
    {
        // Skipped with its NOTICE, for the children too.
        return crate::ddl::alter_table_action(txn, current, action, false, env, state);
    }
    if only
        && let A::AddConstraint(ir::TableConstraint { kind: ir::TableConstraintKind::ForeignKey { references, .. }, .. }) = action
        && txn.catalog().is_partitioned(table.oid)
    {
        let target = txn.catalog().lookup_table(&references.table)?;
        return Err(SqlError::new(
            code::WRONG_OBJECT_TYPE,
            format!("cannot use ONLY for foreign key on partitioned table \"{}\" referencing relation \"{}\"", table.name, target.name),
        ));
    }
    let has_children = !txn.catalog().inherit_children(table.oid).is_empty() || !txn.catalog().partitions(table.oid).is_empty();
    if only && has_children && matches!(action, A::DropExpression { .. }) {
        return Err(SqlError::feature_not_supported("ALTER TABLE / DROP EXPRESSION must be applied to child tables too"));
    }
    if let A::RenameConstraint { old, .. } = action
        && renames_children(txn.catalog(), &table, old)
    {
        return rename_constraint(txn, &table, action, old, only, env, state);
    }
    check_inherited(txn.catalog(), &table, action)?;
    if let A::DropColumn { name, .. } = action
        && only
        && table.column_index(name).is_some()
        && !txn.catalog().partitions(table.oid).is_empty()
    {
        return Err(table_def_error("cannot drop column from only the partitioned table when partitions exist")
            .with_hint("Do not specify the ONLY keyword."));
    }
    if only {
        if let A::ValidateConstraint { name } = action {
            if validate_only_needs_children(txn.catalog(), &table, name) {
                return Err(table_def_error("constraint must be validated on child tables too"));
            }
        } else if has_children {
            // Postgres adds (or merges) the constraint on this table before refusing an ONLY
            // action that would have to reach its children: duplicate names and NOT NULL
            // conflicts are reported first.
            if matches!(action, A::AddConstraint(_)) {
                let snapshot = txn.catalog().clone();
                let table = snapshot.table_q(current).cloned().ok_or_else(|| SqlError::undefined_table(&current.name))?;
                let b = Binder::new(&snapshot, &[]);
                b.set_ddl_role(env);
                crate::bind::bind_alter_table(&b, &table, action, state)?;
            }
            check_only(action)?;
        }
    }
    if let A::DropColumn { name, cascade, .. } = action {
        crate::column_drop::prepare(txn, &table, name, !only, *cascade, env, state)?;
    }
    if once_per_table(action) {
        return alter_each(txn, &table, action, !only, env, state);
    }
    alter_tree(txn, current, action, !only, env, state)
}

/// Actions that change each table below the parent once, however many paths lead to it.
fn once_per_table(action: &A) -> bool {
    matches!(
        action,
        A::RenameColumn { .. }
            | A::AlterType { .. }
            | A::SetDefault { .. }
            | A::DropDefault { .. }
            | A::SetStatistics { .. }
            | A::SetStorage { .. }
            | A::SetExpression { .. }
            | A::DropExpression { .. }
    )
}

/// Applies the action to `table` and, with `recurse`, once to each table that inherits from it
/// (`find_all_inheritors`). A rename starts below the parent (`renameatt_internal`), the others
/// at the parent (`ATSimpleRecursion`, `ATPrepAlterColumnType`).
fn alter_each(
    txn: &mut Txn,
    table: &Arc<TableDef>,
    action: &A,
    recurse: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QualName> {
    let mut tables = vec![Arc::clone(table)];
    if recurse {
        tables.extend(txn.catalog().inherit_descendants(table.oid));
    }
    let tree: Vec<Oid> = tables.iter().map(|t| t.oid).collect();
    let rename = matches!(action, A::RenameColumn { .. });
    if let A::AlterType { column, ty, collation, using } = action
        && let Err(outside) = tables.iter().skip(1).try_for_each(|t| check_outside_parent(txn.catalog(), t, &tree, action))
    {
        // PostgreSQL finds this while it prepares the statement: after the errors in the action
        // itself, before those of dependent objects and of the rows.
        let b = Binder::new(txn.catalog(), &[]);
        b.set_ddl_role(env);
        crate::bind::bind_new_type(&b, table, column, ty, collation.as_ref(), using.as_ref())?;
        // Who uses the row type is checked when a table is rewritten, except for a virtual column,
        // which never is: PostgreSQL then checks each table as it prepares it, parents first.
        let is_virtual = table.column_index(column).is_some_and(|slot| {
            let c = &table.columns[slot];
            c.generated.is_some() && c.generated_kind == pgmem_ir::GeneratedKind::Virtual
        });
        if is_virtual {
            for t in &tables {
                if t.oid != table.oid {
                    check_outside_parent(txn.catalog(), t, &tree, action)?;
                }
                crate::rowtype_deps::check_alter(txn.catalog(), t, action)?;
            }
        }
        return Err(outside);
    }
    if rename {
        tables.rotate_left(1);
    }
    for t in &tables {
        if rename && t.oid != table.oid {
            check_outside_parent(txn.catalog(), t, &tree, action)?;
        }
        crate::ddl::alter_table_action(txn, &t.qualified(), action, recurse, env, state)?;
    }
    Ok(table.qualified())
}

/// Refuses to rename or retype a column that `child` also inherits from a parent outside `tree`.
fn check_outside_parent(catalog: &Catalog, child: &TableDef, tree: &[Oid], action: &A) -> SqlResult<()> {
    let (A::RenameColumn { old: name, .. } | A::AlterType { column: name, .. }) = action else { return Ok(()) };
    let Some(slot) = child.column_index(name) else { return Ok(()) };
    let count = catalog.column_inheritance(child.oid, slot).count;
    if usize::try_from(count).is_ok_and(|count| count <= parents_in(catalog, child.oid, tree)) {
        return Ok(());
    }
    Err(table_def_error(match action {
        A::RenameColumn { .. } => format!("cannot rename inherited column \"{name}\""),
        _ => format!("cannot alter inherited column \"{name}\" of relation \"{}\"", child.name),
    }))
}

/// How many direct parents of `table` are in `tree`.
fn parents_in(catalog: &Catalog, table: Oid, tree: &[Oid]) -> usize {
    catalog.inherit_parents(table).iter().filter(|p| tree.contains(p)).count()
}

/// Whether renaming constraint `name` renames its copies on the children too.
pub(crate) fn renames_children(catalog: &Catalog, table: &TableDef, name: &str) -> bool {
    inheritable_checks(catalog, table).any(|c| c.name == name)
        || table.live_columns().any(|(_, c)| c.not_null && !c.not_null_no_inherit && not_null_name(table, c) == name)
}

/// Renames a CHECK or NOT NULL constraint that children inherit (`rename_constraint_internal`): on
/// every table below `table`, each once and by the constraint's name there, then on `table`. A table
/// that also inherits it from a parent outside this tree refuses.
fn rename_constraint(
    txn: &mut Txn,
    table: &TableDef,
    action: &A,
    old: &str,
    only: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QualName> {
    let descendants = tables_below(txn.catalog(), table.oid);
    if only && !descendants.is_empty() {
        return Err(table_def_error(format!("inherited constraint \"{old}\" must be renamed in child tables too")));
    }
    let tree: Vec<Oid> = std::iter::once(table.oid).chain(descendants.iter().map(|t| t.oid)).collect();
    for t in descendants.iter().map(|t| &**t).chain(std::iter::once(table)) {
        let catalog = txn.catalog();
        let expected = if t.oid == table.oid {
            0
        } else if catalog.partition_of(t.oid).is_some() {
            1
        } else {
            parents_in(catalog, t.oid, &tree)
        };
        if inherited_count(catalog, t, old).is_some_and(|count| usize::try_from(count).is_ok_and(|count| count > expected)) {
            return Err(table_def_error(format!("cannot rename inherited constraint \"{old}\"")));
        }
        crate::ddl::alter_table_action(txn, &t.qualified(), action, false, env, state)?;
    }
    Ok(table.qualified())
}

/// How many parents constraint `name` of `table`, a NOT NULL one too, is inherited from.
fn inherited_count(catalog: &Catalog, table: &TableDef, name: &str) -> Option<i16> {
    if let Some(con) = table.constraints.iter().find(|c| c.name == name) {
        return Some(catalog.table_constraint_inheritance(table.oid, con).count);
    }
    let (slot, _) = table.live_columns().find(|(_, c)| c.not_null && not_null_name(table, c) == name)?;
    Some(catalog.not_null_inheritance(table.oid, slot).count)
}

/// The partitions or inheritance children below `table`, each once, nearest first.
fn tables_below(catalog: &Catalog, table: Oid) -> Vec<Arc<TableDef>> {
    let mut below = catalog.inherit_descendants(table);
    let mut parent = Some(table);
    let mut visited = 0;
    while let Some(oid) = parent {
        below.extend(catalog.partitions(oid).into_iter().map(|(part, _)| part));
        parent = below.get(visited).map(|t| t.oid);
        visited += 1;
    }
    below
}

/// Whether `ALTER TABLE ONLY ... VALIDATE CONSTRAINT` would skip inherited CHECK or NOT NULL
/// copies: the constraint is not validated yet and at least one child or partition has a copy.
fn validate_only_needs_children(catalog: &Catalog, table: &TableDef, name: &str) -> bool {
    if let Some(con) = table.constraints.iter().find(|c| c.name == name && matches!(c.kind, ConstraintKind::Check { .. })) {
        if con.validated {
            return false;
        }
        let inherited = |child: &TableDef| {
            child.constraints.iter().any(|c| {
                c.name == name
                    && matches!(c.kind, ConstraintKind::Check { .. })
                    && catalog.table_constraint_inheritance(child.oid, c).count > 0
            })
        };
        return catalog.partitions(table.oid).iter().any(|(child, _)| inherited(child))
            || catalog.inherit_children(table.oid).iter().filter_map(|oid| catalog.table_by_oid(*oid)).any(|child| inherited(child));
    }
    let Some((_, col)) = table.live_columns().find(|(_, c)| c.not_null && not_null_name(table, c) == name) else {
        return false;
    };
    if col.not_null_validated || col.not_null_no_inherit {
        return false;
    }
    let column = col.name.clone();
    let inherited = |child: &TableDef| {
        child.live_columns().any(|(slot, c)| c.name == column && c.not_null && catalog.not_null_inheritance(child.oid, slot).count > 0)
    };
    catalog.partitions(table.oid).iter().any(|(child, _)| inherited(child))
        || catalog.inherit_children(table.oid).iter().filter_map(|oid| catalog.table_by_oid(*oid)).any(|child| inherited(child))
}

/// ADD CONSTRAINT of a CHECK named like a purely inherited one (`MergeWithExistingConstraint`):
/// the same expression merges into it (returns true; the children already have it), unless the
/// new one is NO INHERIT. A different expression is left to the duplicate-name error.
fn merge_added_check(
    txn: &mut Txn,
    table: &TableDef,
    name: Option<&str>,
    expr: &ir::Expr,
    no_inherit: bool,
    not_valid: bool,
    state: &StatementState,
) -> SqlResult<bool> {
    let catalog = txn.catalog();
    let Some(existing) = name.and_then(|n| table.constraints.iter().find(|c| c.name == n)) else { return Ok(false) };
    let mut inh = catalog.constraint_inheritance(existing.oid);
    if inh.local || inh.count == 0 || catalog.partition_of(table.oid).is_some() {
        return Ok(false);
    }
    if check_expr(existing) != Some(&crate::usertypes::qualify_shared_in_expr(expr, table, catalog)) {
        return Ok(false);
    }
    if no_inherit {
        return Err(conflicts_with_inherited(&existing.name, &table.name));
    }
    if !not_valid && !existing.validated {
        return Err(conflicts_with_not_valid(&existing.name, "relation", &table.name));
    }
    inh.local = true;
    txn.catalog_mut().set_constraint_inheritance(existing.oid, inh);
    state.notices.borrow_mut().push(notice(format!("merging constraint \"{}\" with inherited definition", existing.name)));
    Ok(true)
}

/// Actions a child may not apply to what it inherits.
fn check_inherited(catalog: &Catalog, table: &TableDef, action: &A) -> SqlResult<()> {
    let column = |name: &str| table.column_index(name).map(|s| (s, catalog.column_inheritance(table.oid, s)));
    let inherited_col = |name: &str| column(name).is_some_and(|(_, i)| i.count > 0);
    let inherited_con = |name: &str| inherited_count(catalog, table, name).is_some_and(|count| count > 0);
    let partition = catalog.partition_of(table.oid).is_some();
    match action {
        A::DropColumn { name, .. } if inherited_col(name) => Err(table_def_error(format!("cannot drop inherited column \"{name}\""))),
        A::RenameColumn { old, .. } if inherited_col(old) => Err(table_def_error(format!("cannot rename inherited column \"{old}\""))),
        A::AlterType { column, .. } if inherited_col(column) => {
            Err(table_def_error(format!("cannot alter inherited column \"{column}\"")).about(pgmem_types::ErrorRef::Target(column.clone())))
        }
        A::DropExpression { column, .. } if inherited_col(column) => {
            Err(table_def_error("cannot drop generation expression from inherited column"))
        }
        A::DropConstraint { name, .. } if inherited_con(name) => {
            Err(table_def_error(format!("cannot drop inherited constraint \"{name}\" of relation \"{}\"", table.name)))
        }
        A::DropNotNull { column } => match table.column_index(column) {
            Some(s) if partition && catalog.not_null_inheritance(table.oid, s).count > 0 => {
                Err(table_def_error(format!("column \"{column}\" is marked NOT NULL in parent table")))
            }
            Some(s) if catalog.not_null_inheritance(table.oid, s).count > 0 => Err(table_def_error(format!(
                "cannot drop inherited constraint \"{}\" of relation \"{}\"",
                not_null_name(table, &table.columns[s]),
                table.name
            ))),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Actions on a parent that must reach its children (`ONLY` is an error).
fn check_only(action: &A) -> SqlResult<()> {
    match action {
        A::AddColumn { .. } => Err(table_def_error("column must be added to child tables too")),
        A::RenameColumn { old, .. } => Err(table_def_error(format!("inherited column \"{old}\" must be renamed in child tables too"))),
        A::AlterType { column, .. } => {
            Err(table_def_error(format!("type of inherited column \"{column}\" must be changed in child tables too")))
        }
        A::AddConstraint(c)
            if matches!(c.kind, ir::TableConstraintKind::Check(_) | ir::TableConstraintKind::NotNull(_)) && !c.timing.no_inherit =>
        {
            Err(table_def_error("constraint must be added to child tables too"))
        }
        _ => Ok(()),
    }
}

/// Applies the action to `current`, then propagates it to its direct children.
fn alter_tree(
    txn: &mut Txn,
    current: &QualName,
    action: &A,
    recurse: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QualName> {
    alter_tree_with(txn, current, action, recurse, env, state, &|_| ())
}

/// `alter_tree`, running `fix` on the table between its own change and its children's.
fn alter_tree_with(
    txn: &mut Txn,
    current: &QualName,
    action: &A,
    recurse: bool,
    env: &SessionEnv,
    state: &StatementState,
    fix: &dyn Fn(&mut Txn),
) -> SqlResult<QualName> {
    let before = txn.catalog().table_q(current).cloned().ok_or_else(|| SqlError::undefined_table(&current.name))?;
    let new_name = crate::ddl::alter_table_action(txn, current, action, recurse, env, state)?;
    fix(txn);
    let Some(after) = txn.catalog().table_q(&new_name).cloned() else { return Ok(new_name) };
    let added = added_check(&before, &after);
    if let (A::AddConstraint(c), Some(con)) = (action, added)
        && c.timing.no_inherit
    {
        txn.catalog_mut().set_no_inherit(con.oid, true);
    }
    if let A::AddConstraint(c) = action
        && let ir::TableConstraintKind::NotNull(column) = &c.kind
        && let Some(slot) = before.column_index(column)
        && before.columns[slot].not_null
        && after.column(column).is_some_and(|x| x.not_null)
    {
        let mut inh = txn.catalog().not_null_inheritance(before.oid, slot);
        if inh.count > 0 && !inh.local {
            inh.local = true;
            txn.catalog_mut().set_not_null_inheritance(before.oid, slot, inh);
        }
    }
    if let A::DropColumn { name, .. } = action
        && let Some(slot) = before.column_index(name)
    {
        txn.catalog_mut().set_column_inheritance(before.oid, slot, Inherited::default());
        txn.catalog_mut().set_not_null_inheritance(before.oid, slot, Inherited::default());
    }
    let children = txn.catalog().inherit_children(before.oid);
    for oid in children {
        // Read here, not before the loop: an earlier child can be a parent of this one too, and
        // has then changed it already.
        let Some(child) = txn.catalog().table_by_oid(oid).cloned() else { continue };
        let step = Step { before: &before, after: &after, child: &child, recurse };
        propagate(txn, &step, action, env, state)?;
    }
    Ok(new_name)
}

/// The CHECK constraint an ADD CONSTRAINT created.
fn added_check(before: &TableDef, after: &TableDef) -> Option<Constraint> {
    after.constraints.iter().find(|c| check_expr(c).is_some() && !before.has_constraint(&c.name)).cloned()
}

struct Step<'a> {
    before: &'a TableDef,
    after: &'a TableDef,
    child: &'a TableDef,
    recurse: bool,
}

fn propagate(txn: &mut Txn, s: &Step, action: &A, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    match action {
        A::AddColumn { column, .. } => add_column(txn, s, column, env, state),
        A::DropColumn { name, cascade, .. } => drop_column(txn, s, name, *cascade, env, state),
        A::AddConstraint(c) if matches!(c.kind, ir::TableConstraintKind::Check(_)) && !c.timing.no_inherit => {
            add_check(txn, s, c, env, state)
        }
        A::AddConstraint(c)
            if let ir::TableConstraintKind::NotNull(column) = &c.kind
                && !c.timing.no_inherit =>
        {
            if s.before.column(column).is_some_and(|before| before.not_null) {
                return Ok(());
            }
            add_not_null(txn, s, c, column, env, state)
        }
        A::DropConstraint { name, cascade, .. } => drop_check(txn, s, name, *cascade, env, state),
        A::ValidateConstraint { name } => validate_check(txn, s, name, env, state),
        A::SetNotNull { column } if s.recurse && !s.before.column(column).is_some_and(|before| before.not_null) => {
            set_not_null(txn, s, column, env, state)
        }
        A::DropNotNull { column } if s.before.column(column).is_some_and(|c| c.not_null && !c.not_null_no_inherit) => {
            drop_not_null(txn, s, column, env, state)
        }
        _ => Ok(()),
    }
}

/// The column definition a child gets for a column added to its parent: the parent's resolved
/// type and default (a serial's sequence is the parent's), its NOT NULL. (Its CHECKs are actions of their own.)
fn child_column(column: &ir::ColumnDef, added: &ColumnDef) -> ir::ColumnDef {
    let mut c = column.clone();
    let serial = match c.ty.name.as_str() {
        "serial" | "serial4" => Some("int4"),
        "bigserial" | "serial8" => Some("int8"),
        "smallserial" | "serial2" => Some("int2"),
        _ => None,
    };
    c.constraints.retain(|k| {
        matches!(
            k.kind,
            ir::ColumnConstraintKind::NotNull
                | ir::ColumnConstraintKind::Null
                | ir::ColumnConstraintKind::Default(_)
                | ir::ColumnConstraintKind::Collate(_)
                | ir::ColumnConstraintKind::Generated { .. }
                | ir::ColumnConstraintKind::Storage(_)
                | ir::ColumnConstraintKind::Compression(_)
        )
    });
    if added.not_null && added.not_null_no_inherit {
        // A parent's NOT NULL NO INHERIT constraint is not copied: the child column is
        // nullable (unless the child has its own declaration).
        c.constraints.retain(|k| !matches!(k.kind, ir::ColumnConstraintKind::NotNull));
    }
    if let Some(base) = serial {
        c.ty.name = base.to_owned();
        let timing = ir::ConstraintTiming::default();
        if !added.not_null_no_inherit {
            c.constraints.push(ir::ColumnConstraint {
                name: None,
                kind: ir::ColumnConstraintKind::NotNull,
                timing,
                reloptions: Vec::new(),
            });
        }
        if let Some(d) = &added.default {
            c.constraints.push(ir::ColumnConstraint {
                name: None,
                kind: ir::ColumnConstraintKind::Default(d.clone()),
                timing,
                reloptions: Vec::new(),
            });
        }
    }
    // An inherited NOT NULL constraint keeps the parent's chosen name.
    for con in &mut c.constraints {
        if matches!(con.kind, ir::ColumnConstraintKind::NotNull) && con.name.is_none() {
            con.name.clone_from(&added.not_null_name);
        }
    }
    c
}

fn add_column(txn: &mut Txn, s: &Step, column: &ir::ColumnDef, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(added) = s.after.column(&column.name) else { return Ok(()) };
    let catalog = txn.catalog();
    if let Some(slot) = s.child.column_index(&column.name) {
        let existing = &s.child.columns[slot];
        if existing.ty != added.ty || existing.typmod != added.typmod {
            return Err(mismatch(format!("child table \"{}\" has different type for column \"{}\"", s.child.name, column.name)));
        }
        if existing.collation != added.collation {
            return Err(SqlError::new(
                code::COLLATION_MISMATCH,
                format!("child table \"{}\" has different collation for column \"{}\"", s.child.name, column.name),
            )
            .with_detail(format!("{} versus {}", collation_text(catalog, added), collation_text(catalog, existing))));
        }
        let mut inh = catalog.column_inheritance(s.child.oid, slot);
        inh.count += 1;
        txn.catalog_mut().set_column_inheritance(s.child.oid, slot, inh);
        state.notices.borrow_mut().push(notice(format!("merging definition of column \"{}\" for child \"{}\"", column.name, s.child.name)));
        if added.not_null && !added.not_null_no_inherit {
            // The NOT NULL written with the column is a constraint of its own, that recurses too.
            let not_null = ir::TableConstraint {
                name: None,
                kind: ir::TableConstraintKind::NotNull(column.name.clone()),
                timing: ir::ConstraintTiming::default(),
                reloptions: Vec::new(),
                include: Vec::new(),
            };
            return add_not_null(txn, s, &not_null, &column.name, env, state);
        }
        return Ok(());
    }
    let action = A::AddColumn { if_not_exists: false, column: child_column(column, added) };
    let q = alter_tree(txn, &s.child.qualified(), &action, true, env, state)?;
    let Some(child) = txn.catalog().table_q(&q).cloned() else { return Ok(()) };
    if let Some(slot) = child.column_index(&column.name) {
        txn.catalog_mut().set_column_inheritance(child.oid, slot, Inherited::FROM_PARENT);
        if child.columns[slot].not_null {
            txn.catalog_mut().set_not_null_inheritance(child.oid, slot, Inherited::FROM_PARENT);
        }
    }
    Ok(())
}

/// Drops a child's copy of a dropped parent column when it inherited only that copy (Postgres'
/// `ATExecDropColumn` recursion); otherwise the child keeps it with one parent fewer.
fn drop_column(txn: &mut Txn, s: &Step, name: &str, cascade: bool, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(slot) = s.child.column_index(name) else { return Ok(()) };
    let mut inh = txn.catalog().column_inheritance(s.child.oid, slot);
    if s.recurse && inh.count == 1 && !inh.local {
        txn.catalog_mut().set_column_inheritance(s.child.oid, slot, Inherited::default());
        let action = A::DropColumn { name: name.to_owned(), if_exists: false, cascade };
        return alter_tree(txn, &s.child.qualified(), &action, true, env, state).map(|_| ());
    }
    inh.count = (inh.count - 1).max(0);
    if !s.recurse {
        inh.local = true;
    }
    txn.catalog_mut().set_column_inheritance(s.child.oid, slot, inh);
    Ok(())
}

fn add_check(txn: &mut Txn, s: &Step, c: &ir::TableConstraint, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(added) = added_check(s.before, s.after) else { return Ok(()) };
    if let Some(existing) = s.child.constraints.iter().find(|x| x.name == added.name) {
        if check_expr(existing) != check_expr(&added) {
            return Err(SqlError::new(
                code::DUPLICATE_OBJECT,
                format!("constraint \"{}\" for relation \"{}\" already exists", added.name, s.child.name),
            ));
        }
        if txn.catalog().is_no_inherit(existing.oid) {
            return Err(conflicts_with_non_inherited(&added.name, "relation", &s.child.name));
        }
        if added.validated && !existing.validated {
            return Err(conflicts_with_not_valid(&added.name, "relation", &s.child.name));
        }
        let mut inh = txn.catalog().constraint_inheritance(existing.oid);
        inh.count += 1;
        txn.catalog_mut().set_constraint_inheritance(existing.oid, inh);
        state.notices.borrow_mut().push(notice(format!("merging constraint \"{}\" with inherited definition", added.name)));
        return Ok(());
    }
    let mut c = c.clone();
    c.name = Some(added.name.clone());
    let q = alter_tree(txn, &s.child.qualified(), &A::AddConstraint(c), true, env, state)?;
    let con = txn.catalog().table_q(&q).and_then(|t| t.constraints.iter().find(|x| x.name == added.name).map(|x| x.oid));
    if let Some(o) = con {
        txn.catalog_mut().set_constraint_inheritance(o, Inherited::FROM_PARENT);
    }
    Ok(())
}

fn add_not_null(txn: &mut Txn, s: &Step, c: &ir::TableConstraint, column: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(slot) = s.child.column_index(column) else { return Ok(()) };
    let name = s.after.column(column).map(|col| not_null_name(s.after, col));
    if s.child.columns[slot].not_null {
        crate::bind::ddl::check_not_null_merge(s.child, &s.child.columns[slot], c.timing)?;
        let mut inh = txn.catalog().not_null_inheritance(s.child.oid, slot);
        inh.count += 1;
        txn.catalog_mut().set_not_null_inheritance(s.child.oid, slot, inh);
        return Ok(());
    }
    let mut child_con = c.clone();
    child_con.name.clone_from(&name);
    let q = alter_tree(txn, &s.child.qualified(), &A::AddConstraint(child_con), true, env, state)?;
    let Some(child) = txn.catalog().table_q(&q).cloned() else { return Ok(()) };
    if let Some(cslot) = child.column_index(column) {
        let mut def = (*child).clone();
        def.columns[cslot].not_null_name.clone_from(&name);
        txn.catalog_mut().replace_table(&child.qualified(), def);
        txn.catalog_mut().set_not_null_inheritance(child.oid, cslot, Inherited::FROM_PARENT);
    }
    Ok(())
}

fn drop_check(txn: &mut Txn, s: &Step, name: &str, cascade: bool, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    // A NOT NULL constraint, by name (regular inheritance children).
    if let Some((_, pcol)) = s.before.live_columns().find(|(_, c)| c.not_null && not_null_name(s.before, c) == name) {
        if !pcol.not_null_no_inherit
            && let Some(cslot) = s.child.column_index(&pcol.name)
        {
            let child_col = &s.child.columns[cslot];
            if child_col.not_null {
                let mut inh = txn.catalog().not_null_inheritance(s.child.oid, cslot);
                if inh.count > 0 {
                    if s.recurse && inh.count == 1 && !inh.local {
                        txn.catalog_mut().set_not_null_inheritance(s.child.oid, cslot, Inherited::default());
                        let action = A::DropConstraint { name: name.to_owned(), if_exists: false, cascade };
                        return alter_tree(txn, &s.child.qualified(), &action, true, env, state).map(|_| ());
                    }
                    inh.count -= 1;
                    if !s.recurse {
                        inh.local = true;
                    }
                    txn.catalog_mut().set_not_null_inheritance(s.child.oid, cslot, inh);
                }
            }
        }
        return Ok(());
    }
    let Some(dropped) = s.before.constraints.iter().find(|c| c.name == name) else { return Ok(()) };
    if check_expr(dropped).is_none() || txn.catalog().is_no_inherit(dropped.oid) {
        return Ok(());
    }
    let Some(con) = s.child.constraints.iter().find(|c| c.name == name && check_expr(c).is_some()) else { return Ok(()) };
    let mut inh = txn.catalog().constraint_inheritance(con.oid);
    if inh.count == 0 {
        return Ok(());
    }
    if s.recurse && inh.count == 1 && !inh.local {
        txn.catalog_mut().set_constraint_inheritance(con.oid, Inherited::default());
        let action = A::DropConstraint { name: name.to_owned(), if_exists: false, cascade };
        return alter_tree(txn, &s.child.qualified(), &action, true, env, state).map(|_| ());
    }
    inh.count -= 1;
    if !s.recurse {
        inh.local = true;
    }
    txn.catalog_mut().set_constraint_inheritance(con.oid, inh);
    Ok(())
}

fn validate_check(txn: &mut Txn, s: &Step, name: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    if !s.recurse {
        return Ok(());
    }
    // A NOT NULL constraint, by name.
    if let Some((_, pcol)) = s.before.live_columns().find(|(_, c)| c.not_null && not_null_name(s.before, c) == name) {
        if pcol.not_null_no_inherit {
            return Ok(());
        }
        if let Some((cslot, ccol)) = s.child.live_columns().find(|(_, c)| c.name == pcol.name)
            && ccol.not_null
            && txn.catalog().not_null_inheritance(s.child.oid, cslot).count > 0
        {
            let action = A::ValidateConstraint { name: not_null_name(s.child, ccol) };
            return alter_tree(txn, &s.child.qualified(), &action, true, env, state).map(|_| ());
        }
        return Ok(());
    }
    let Some(parent) = s.before.constraints.iter().find(|c| c.name == name && matches!(c.kind, ConstraintKind::Check { .. })) else {
        return Ok(());
    };
    let Some(con) = s.child.constraints.iter().find(|c| c.name == name && matches!(c.kind, ConstraintKind::Check { .. })) else {
        return Ok(());
    };
    if txn.catalog().constraint_inheritance(con.oid).count == 0 {
        return Ok(());
    }
    let action = A::ValidateConstraint { name: parent.name.clone() };
    alter_tree(txn, &s.child.qualified(), &action, true, env, state).map(|_| ())
}

fn set_not_null(txn: &mut Txn, s: &Step, column: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(slot) = s.child.column_index(column) else { return Ok(()) };
    if s.child.columns[slot].not_null {
        if s.child.columns[slot].not_null_no_inherit {
            return Err(SqlError::feature_not_supported(format!(
                "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"",
                not_null_name(s.child, &s.child.columns[slot]),
                s.child.name
            )));
        }
        let mut inh = txn.catalog().not_null_inheritance(s.child.oid, slot);
        inh.count += 1;
        txn.catalog_mut().set_not_null_inheritance(s.child.oid, slot, inh);
        return Ok(());
    }
    // The child's constraint takes the parent's name (and passes it on).
    let name = s.after.column(column).map(|c| not_null_name(s.after, c));
    let child = s.child.oid;
    let fix = |txn: &mut Txn| {
        if let Some(t) = txn.catalog().table_by_oid(child).cloned() {
            let mut def = (*t).clone();
            def.columns[slot].not_null_name.clone_from(&name);
            txn.catalog_mut().replace_table(&t.qualified(), def);
        }
        txn.catalog_mut().set_not_null_inheritance(child, slot, Inherited::FROM_PARENT);
    };
    alter_tree_with(txn, &s.child.qualified(), &A::SetNotNull { column: column.to_owned() }, true, env, state, &fix).map(|_| ())
}

fn drop_not_null(txn: &mut Txn, s: &Step, column: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(slot) = s.child.column_index(column) else { return Ok(()) };
    let mut inh = txn.catalog().not_null_inheritance(s.child.oid, slot);
    if inh.count == 0 || !s.before.column(column).is_some_and(|c| c.not_null) {
        return Ok(());
    }
    if s.recurse && inh.count == 1 && !inh.local {
        txn.catalog_mut().set_not_null_inheritance(s.child.oid, slot, Inherited::default());
        return alter_tree(txn, &s.child.qualified(), &A::DropNotNull { column: column.to_owned() }, true, env, state).map(|_| ());
    }
    inh.count -= 1;
    if !s.recurse {
        inh.local = true;
    }
    txn.catalog_mut().set_not_null_inheritance(s.child.oid, slot, inh);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// ALTER TABLE ... [NO] INHERIT

fn parent_table(catalog: &Catalog, name: &ir::ObjectName) -> SqlResult<Arc<TableDef>> {
    match catalog.lookup_relation(name)? {
        Some(Relation::Table(t)) if t.matview.is_none() => Ok(t),
        Some(r) => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", r.name()))),
        None => Err(SqlError::undefined_table(&name.to_string())),
    }
}

/// The child must already have the parent's columns (same types, NOT NULL where the parent
/// has it) and inheritable CHECK constraints.
fn check_compatible(catalog: &Catalog, child: &TableDef, parent: &TableDef) -> SqlResult<()> {
    for (_, p) in parent.live_columns() {
        let Some(c) = child.column(&p.name) else {
            return Err(mismatch(format!("child table is missing column \"{}\"", p.name)));
        };
        if c.ty != p.ty || c.typmod != p.typmod {
            return Err(mismatch(format!("child table \"{}\" has different type for column \"{}\"", child.name, p.name)));
        }
        if c.collation != p.collation {
            return Err(SqlError::new(
                code::COLLATION_MISMATCH,
                format!("child table \"{}\" has different collation for column \"{}\"", child.name, p.name),
            ));
        }
        if p.not_null && !p.not_null_no_inherit {
            if !c.not_null {
                return Err(mismatch(format!("column \"{}\" in child table \"{}\" must be marked NOT NULL", p.name, child.name)));
            }
            if c.not_null_no_inherit {
                return Err(conflicts_with_non_inherited(&not_null_name(child, c), "child table", &child.name));
            }
        }
        check_generated_match(c, p)?;
    }
    check_inheritable_checks(catalog, child, parent)
}

/// `MergeConstraintsIntoExisting`: the child must already have the parent's inheritable CHECK
/// constraints, with the same names and expressions.
pub(crate) fn check_inheritable_checks(catalog: &Catalog, child: &TableDef, parent: &TableDef) -> SqlResult<()> {
    let same = |c: &Constraint, pc: &Constraint| {
        let text = |t: &TableDef, c: &Constraint| check_expr(c).and_then(|e| crate::deparse::deparse_predicate(catalog, t, e).ok());
        check_expr(c) == check_expr(pc) || text(child, c).is_some_and(|x| text(parent, pc) == Some(x))
    };
    // The first one missing by name is reported, as PostgreSQL reads them through that index.
    let mut checks: Vec<&Constraint> = inheritable_checks(catalog, parent).collect();
    checks.sort_by(|a, b| a.name.cmp(&b.name));
    for pc in checks {
        match child.constraints.iter().find(|c| c.name == pc.name) {
            None => return Err(mismatch(format!("child table is missing constraint \"{}\"", pc.name))),
            Some(c) if !same(c, pc) => {
                return Err(mismatch(format!(
                    "child table \"{}\" has different definition for check constraint \"{}\"",
                    child.name, pc.name
                )));
            }
            Some(c) if catalog.is_no_inherit(c.oid) => {
                return Err(conflicts_with_non_inherited(&pc.name, "child table", &child.name));
            }
            Some(c) if pc.validated && !c.validated => {
                return Err(conflicts_with_not_valid(&pc.name, "child table", &child.name));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Adds `delta` parents' worth of inheritance to the child's columns and constraints that
/// match the parent's; at zero they become local (Postgres' `RemoveInheritance`).
fn adjust_counts(cat: &mut Catalog, child: &TableDef, parent: &TableDef, delta: i16) {
    let bump = |mut inh: Inherited| {
        inh.count = (inh.count + delta).max(0);
        if inh.count == 0 {
            inh.local = true;
        }
        inh
    };
    for (_, p) in parent.live_columns() {
        let Some(slot) = child.column_index(&p.name) else { continue };
        let inh = bump(cat.column_inheritance(child.oid, slot));
        cat.set_column_inheritance(child.oid, slot, inh);
        if p.not_null && !p.not_null_no_inherit && child.columns[slot].not_null {
            let inh = bump(cat.not_null_inheritance(child.oid, slot));
            cat.set_not_null_inheritance(child.oid, slot, inh);
        }
    }
    let checks: Vec<String> = inheritable_checks(cat, parent).map(|c| c.name.clone()).collect();
    for c in child.constraints.iter().filter(|c| checks.contains(&c.name)) {
        let inh = bump(cat.constraint_inheritance(c.oid));
        cat.set_constraint_inheritance(c.oid, inh);
    }
}

/// `ALTER TABLE child INHERIT parent`.
fn add_parent(txn: &mut Txn, child: &TableDef, name: &ir::ObjectName) -> SqlResult<()> {
    let catalog = txn.catalog();
    let parent = parent_table(catalog, name)?;
    if catalog.partition_of(child.oid).is_some() {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot change inheritance of a partition"));
    }
    if catalog.is_partitioned(child.oid) {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot change inheritance of partitioned table"));
    }
    if catalog.partition_of(parent.oid).is_some() {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot inherit from a partition"));
    }
    if catalog.is_partitioned(parent.oid) {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot inherit from partitioned table \"{}\"", parent.name)));
    }
    if catalog.inherits_from(parent.oid, child.oid) {
        return Err(SqlError::new(code::DUPLICATE_TABLE, "circular inheritance not allowed")
            .with_detail(format!("\"{}\" is already a child of \"{}\".", parent.name, child.name)));
    }
    crate::triggers::check_inheritable(catalog, child)?;
    if catalog.inherit_parents(child.oid).contains(&parent.oid) {
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{}\" would be inherited from more than once", parent.name)));
    }
    check_compatible(catalog, child, &parent)?;
    let mut parents = catalog.inherit_parents(child.oid).to_vec();
    parents.push(parent.oid);
    let cat = txn.catalog_mut();
    adjust_counts(cat, child, &parent, 1);
    cat.set_inherit_parents(child.oid, parents);
    Ok(())
}

/// `ALTER TABLE child NO INHERIT parent`.
fn remove_parent(txn: &mut Txn, child: &TableDef, name: &ir::ObjectName) -> SqlResult<()> {
    let catalog = txn.catalog();
    let parent = parent_table(catalog, name)?;
    if catalog.partition_of(child.oid).is_some() {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot change inheritance of a partition"));
    }
    let mut parents = catalog.inherit_parents(child.oid).to_vec();
    if !parents.contains(&parent.oid) {
        return Err(SqlError::new(
            code::UNDEFINED_TABLE,
            format!("relation \"{}\" is not a parent of relation \"{}\"", parent.name, child.name),
        ));
    }
    parents.retain(|p| *p != parent.oid);
    let cat = txn.catalog_mut();
    adjust_counts(cat, child, &parent, -1);
    cat.set_inherit_parents(child.oid, parents);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Catalogs

/// `(conislocal, coninhcount, connoinherit)` of a `pg_constraint` row.
pub(crate) fn constraint_flags(catalog: &Catalog, table: Oid, oid: Oid, contype: char, conkey: &[usize]) -> (bool, i16, bool) {
    let inh = if contype == 'n' {
        conkey.first().map_or_else(Inherited::default, |a| catalog.not_null_inheritance(table, a - 1))
    } else {
        match catalog.table_by_oid(table).and_then(|t| t.constraints.iter().find(|c| c.oid == oid)) {
            Some(c) => catalog.table_constraint_inheritance(table, c),
            None => catalog.constraint_inheritance(oid),
        }
    };
    let no_inherit = match contype {
        'c' => catalog.is_no_inherit(oid),
        'n' => conkey
            .first()
            .and_then(|a| catalog.table_by_oid(table).and_then(|t| t.columns.get(a - 1).cloned()))
            .is_some_and(|c| c.not_null_no_inherit),
        _ => false,
    };
    (inh.local, inh.count, no_inherit)
}
