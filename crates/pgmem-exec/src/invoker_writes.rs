//! What a write through `security_invoker` views needs of its caller below them (`rewriteTargetView`).
//! Each view on the way to the table hands the statement's privileges on to the relation it reads, on
//! the columns its own are; a statement that reads the view needs SELECT there too, on every column the
//! view uses. The view decides whose privileges those are: its caller's, or its owner's, which are not
//! checked.

use crate::privilege_uses::{Need, statement_uses};
use crate::views::{check_mode, not_updatable_reason, security_invoker, with_invoker_reads};
use pgmem_catalog::{Catalog, Oid, Relation, ViewDef};
use pgmem_ir as ir;
use pgmem_types::SqlResult;
use std::sync::Arc;

/// A view that a statement is written through.
struct Step {
    view: Arc<ViewDef>,
    /// The table or view it reads.
    below: Relation,
    /// A CHECK OPTION makes new rows satisfy its WHERE.
    checked: bool,
}

/// The way of a write to the relation that stores its rows.
#[derive(Default)]
struct Way {
    /// Outermost first.
    steps: Vec<Step>,
    /// The view whose INSTEAD OF triggers take the write.
    trigger_view: Option<Arc<ViewDef>>,
}

/// The way of a write that needs `privilege` on the relation `target`. A statement that a rule replaces,
/// or that fails because a view is not updatable, has none.
fn way(catalog: &Catalog, target: &ir::ObjectName, privilege: char) -> Way {
    let event = match privilege {
        'a' => ir::RuleEvent::Insert,
        'w' => ir::RuleEvent::Update,
        _ => ir::RuleEvent::Delete,
    };
    let mut way = Way::default();
    let mut cascaded = false;
    let Ok(Some(mut rel)) = catalog.find_relation(target) else { return way };
    while let Relation::View(view) = rel {
        if crate::rules::has_instead_trigger(catalog, view.oid, event) {
            way.trigger_view = Some(view);
            return way;
        }
        if crate::rules::is_replaced(catalog, view.oid, event) || not_updatable_reason(&view).is_some() {
            return Way::default();
        }
        let Some(below) = crate::rules::relation_below(catalog, &view) else { return Way::default() };
        let mode = check_mode(&view);
        way.steps.push(Step { view, below: below.clone(), checked: cascaded || mode.is_some() });
        cascaded |= mode == Some(true);
        rel = below;
    }
    way
}

fn name_of(rel: &Relation) -> ir::ObjectName {
    ir::ObjectName(vec![rel.schema().to_owned(), rel.name().to_owned()])
}

/// The relations that subqueries of `exprs`, expressions of `view`, read.
fn subquery_reads(catalog: &Catalog, view: &ViewDef, exprs: Vec<ir::Expr>) -> Vec<ir::ObjectName> {
    let projection = exprs.into_iter().map(|expr| ir::SelectItem::Expr { expr, alias: None }).collect();
    let query = ir::Query::from_body(ir::SetExpr::Select(Box::new(ir::Select { projection, ..Default::default() })));
    let read = view.context.enter(|| {
        let uses = statement_uses(&ir::Statement::Query(Box::new(query)));
        uses.iter().filter_map(|(n, _)| catalog.find_relation(n).ok()?.as_ref().map(name_of)).collect()
    });
    with_invoker_reads(catalog, read)
}

/// What a write that needs `privilege` on `target` needs of the caller below it. `rows`: the statement
/// looks for rows of the target (all but INSERT do).
pub(crate) fn needs_below(catalog: &Catalog, target: &ir::ObjectName, privilege: char, rows: bool) -> Vec<(ir::ObjectName, Need)> {
    let way = way(catalog, target, privilege);
    let mut needs = Vec::new();
    let mut reads = Vec::new();
    for step in way.steps.iter().filter(|s| security_invoker(&s.view)) {
        let below = name_of(&step.below);
        needs.push((below.clone(), Need::Privilege(privilege)));
        needs.push((below, Need::TargetRead));
        if (rows || step.checked)
            && let ir::SetExpr::Select(select) = &step.view.query.body
        {
            reads.extend(subquery_reads(catalog, &step.view, select.selection.iter().cloned().collect()));
        }
    }
    if rows && let Some(view) = way.trigger_view.filter(|v| security_invoker(v)) {
        // Its triggers get the rows that its query finds.
        reads.extend(with_invoker_reads(catalog, vec![name_of(&Relation::View(view))]).into_iter().skip(1));
    }
    needs.extend(reads.into_iter().map(|n| (n, Need::Privilege('r'))));
    needs
}

/// The columns that a statement uses below the views it writes.
#[derive(Default)]
pub(crate) struct UsesBelow {
    /// (relation, column, privilege), as [`crate::bind::Binder::column_use`] lists them.
    pub columns: Vec<(Oid, i16, char)>,
    /// Relations that are read, but by no column: SELECT on any one will do.
    pub no_column: Vec<Oid>,
    /// What the subqueries of the view columns that the statement reads do.
    pub reads: Vec<ir::ObjectName>,
}

/// The columns below `targets`, relations written with a privilege, when the statement uses the columns
/// `used` of the relations it names.
pub(crate) fn uses_below(catalog: &Catalog, targets: &[(ir::ObjectName, char)], used: &[(Oid, i16, char)]) -> SqlResult<UsesBelow> {
    let mut out = UsesBelow::default();
    for (target, privilege) in targets {
        let way = way(catalog, target, *privilege);
        if let Some(view) = way.trigger_view.as_ref().filter(|v| security_invoker(v)) {
            out.columns.extend(Definition::of(catalog, view)?.uses);
        }
        let Some(first) = way.steps.first().filter(|_| way.steps.iter().any(|s| security_invoker(&s.view))) else { continue };
        let of_first = |p: char| used.iter().filter(|u| u.0 == first.view.oid && u.2 == p).map(|u| u.1).collect::<Vec<i16>>();
        let (mut written, mut read) = (of_first(*privilege), of_first('r'));
        let reads = !read.is_empty();
        for step in &way.steps {
            let definition = Definition::of(catalog, &step.view)?;
            let below = step.below.oid();
            let source = |a: &i16| definition.sources.get(usize::try_from(a - 1).ok()?).filter(|s| s.0 == below).map(|s| s.1);
            let written_below: Vec<i16> = written.iter().filter_map(source).collect();
            if security_invoker(&step.view) {
                out.columns.extend(written_below.iter().map(|a| (below, *a, *privilege)));
                if reads && !definition.uses.iter().any(|u| u.0 == below) {
                    out.no_column.push(below);
                }
                // Those of subqueries always, those of what is written when it is read.
                out.columns.extend(definition.uses.iter().filter(|u| reads || way.steps.iter().all(|s| s.below.oid() != u.0)));
                out.reads.extend(subquery_reads(catalog, &step.view, definition.expressions(&step.view, &read)));
            }
            read = read.iter().filter_map(source).collect();
            written = written_below;
        }
    }
    Ok(out)
}

/// What a view's query makes its columns of.
struct Definition {
    /// Per column of the view: the relation and the column there that it is, zeros for none.
    sources: Vec<(Oid, i16)>,
    /// The columns the query reads, of every relation in it.
    uses: Vec<(Oid, i16, char)>,
}

impl Definition {
    fn of(catalog: &Catalog, view: &ViewDef) -> SqlResult<Definition> {
        let binder = crate::bind::Binder::new(catalog, &[]);
        binder.record_column_use();
        let top = crate::bind::Level::new(crate::bind::Scope::default());
        let bound = view.context.enter(|| binder.bind_query(&view.query, &crate::bind::Ctx::new(&top)))?;
        Ok(Definition { sources: bound.columns.iter().map(|c| (c.table_oid, c.attnum)).collect(), uses: binder.column_use() })
    }

    /// The expressions of the columns `read` of `view`. A `*` before one stands for as many columns as
    /// the others leave.
    fn expressions(&self, view: &ViewDef, read: &[i16]) -> Vec<ir::Expr> {
        let ir::SetExpr::Select(select) = &view.query.body else { return Vec::new() };
        let is_star = |i: &&ir::SelectItem| !matches!(i, ir::SelectItem::Expr { .. });
        let stars = select.projection.iter().filter(is_star).count();
        let width = (self.sources.len() + stars).saturating_sub(select.projection.len()).checked_div(stars).unwrap_or(0);
        let mut at = 0;
        let mut out = Vec::new();
        for item in &select.projection {
            let columns = at + 1..at + 1 + if is_star(&item) { width } else { 1 };
            at = columns.end - 1;
            if let ir::SelectItem::Expr { expr, .. } | ir::SelectItem::FieldStar(expr) = item
                && read.iter().any(|a| usize::try_from(*a).is_ok_and(|a| columns.contains(&a)))
            {
                out.push(expr.clone());
            }
        }
        out
    }
}
