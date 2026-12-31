//! MERGE into a view (`rewriteTargetView`): the statement's names are the view's columns, its
//! rows the ones the view shows. An automatically updatable view is written through to its base
//! table: each row of that is projected through the views in between ([`ViewLevel`]). A view with
//! an INSTEAD OF trigger for every action is the target itself; its rows come from its query.

use super::dml::{ViewColumns, physical_scope, target_scope};
use super::{Binder, Clause, Ctx, Level, Purpose, Scope};
use crate::plan::{Expr, Rel};
use pgmem_catalog::{ColumnDef, Oid, Relation, TableDef, TriggerTiming, ViewDef};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, code};
use std::sync::Arc;

/// One view between the statement and the target that stores its rows.
#[derive(Clone, Debug)]
pub struct ViewLevel {
    pub view: String,
    /// The view's WHERE, over the row below it.
    pub filter: Option<Expr>,
    /// A CHECK OPTION makes new rows satisfy `filter`.
    pub checked: bool,
    /// A `security_barrier` view.
    pub barrier: bool,
    /// The view's row, over the row below it.
    pub exprs: Vec<Expr>,
}

/// How the statement sees the target's rows when it names a view.
#[derive(Clone, Debug)]
pub struct MergeView {
    /// Innermost first. The first one's input is the target's row and its system columns.
    pub levels: Vec<ViewLevel>,
    /// How many columns the statement's view has.
    pub width: usize,
}

/// Where a view column comes from: the slot below it, or why it cannot be assigned to.
type Source = Result<usize, &'static str>;

const COMPUTED: &str = "View columns that are not columns of their base relation are not updatable.";
const SYSTEM: &str = "View columns that refer to system columns are not updatable.";
const WHOLE_ROW: &str = "View columns that return whole-row references are not updatable.";

/// The view a MERGE names, resolved.
pub(super) struct ViewTarget {
    /// The view as a table definition: what the statement's names bind to.
    pub shown: Arc<TableDef>,
    /// What stores the rows: the base table, or the view whose INSTEAD OF triggers fire.
    pub table: Arc<TableDef>,
    /// The base table is read with `ONLY`.
    pub only: bool,
    /// The rows of a target with INSTEAD OF triggers.
    pub scan: Option<Rel>,
    pub view: MergeView,
    /// The views of `view.levels`, outermost first.
    chain: Vec<Arc<ViewDef>>,
    /// Per view of `chain`: its columns' sources.
    sources: Vec<Vec<Source>>,
}

/// A view as a table definition, for scopes and trigger calls.
pub(crate) fn view_table(view: &ViewDef) -> TableDef {
    let columns = view
        .columns
        .iter()
        .zip(&view.column_types)
        .map(|(n, (t, typmod))| {
            let mut c = ColumnDef::new(n.clone(), t.clone());
            c.typmod = *typmod;
            c
        })
        .collect();
    TableDef {
        oid: view.oid,
        schema: view.schema.clone(),
        name: view.name.clone(),
        columns,
        constraints: Vec::new(),
        indexes: Vec::new(),
        matview: None,
        of_type: None,
        unlogged: false,
        replident: 'd',
        reloptions: Vec::new(),
        toast_reloptions: Vec::new(),
        has_toast_relation: false,
    }
}

/// The scope of a view's row where a table's has system columns after its own: a view has none,
/// so their slots cannot be named.
pub(super) fn shown_scope(shown: &TableDef, qualifier: &str) -> Scope {
    let mut cols = physical_scope(shown, qualifier).cols;
    cols.extend(hidden_system_cols(qualifier));
    Scope::from_cols(cols)
}

pub(super) fn hidden_system_cols(qualifier: &str) -> impl Iterator<Item = super::ScopeCol> {
    super::system_scope_cols(qualifier).into_iter().map(|mut c| {
        c.dropped = true;
        c
    })
}

/// (`cannot ... view`, `To enable ... the view`, trigger event) of an action; None for DO NOTHING.
fn action_words(action: &ir::MergeAction) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match action {
        ir::MergeAction::Insert { .. } => ("insert into", "inserting into", "INSERT"),
        ir::MergeAction::Update(_) => ("update", "updating", "UPDATE"),
        ir::MergeAction::Delete => ("delete from", "deleting from", "DELETE"),
        ir::MergeAction::DoNothing => return None,
    })
}

/// Whether `view` has an INSTEAD OF row trigger for `action` (`view_has_instead_trigger`, which
/// does not ask whether it is enabled).
fn has_trigger(b: &Binder, view: Oid, action: &ir::MergeAction) -> bool {
    b.catalog.table_triggers(view).iter().any(|t| {
        t.timing == TriggerTiming::InsteadOf
            && match action {
                ir::MergeAction::Insert { .. } => t.insert,
                ir::MergeAction::Update(_) => t.update.is_some(),
                ir::MergeAction::Delete => t.delete,
                ir::MergeAction::DoNothing => false,
            }
    })
}

/// `error_view_not_updatable`: names the first action without a trigger.
fn not_updatable(b: &Binder, view: &ViewDef, m: &ir::Merge, reason: &str) -> SqlError {
    let missing = m.clauses.iter().find(|c| !has_trigger(b, view.oid, &c.action) && action_words(&c.action).is_some());
    let (what, gerund, event) = missing.and_then(|c| action_words(&c.action)).unwrap_or(("merge into", "merging into", "MERGE"));
    SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("cannot {what} view \"{}\"", view.name))
        .with_detail(reason)
        .with_hint(format!("To enable {gerund} the view using MERGE, provide an INSTEAD OF {event} trigger."))
}

/// Runs `f` with row-level security as inside the views of `chain`, outermost first.
pub(super) fn as_owners<T>(b: &Binder, chain: &[Arc<ViewDef>], f: impl FnOnce() -> T) -> T {
    match chain.split_first() {
        Some((v, below)) => b.as_view_owner(v, || as_owners(b, below, f)),
        None => f(),
    }
}

/// Resolves view `outer`, the target of `m`.
pub(super) fn resolve(b: &Binder, m: &ir::Merge, outer: Arc<ViewDef>) -> SqlResult<ViewTarget> {
    let shown = Arc::new(view_table(&outer));
    let mut chain: Vec<Arc<ViewDef>> = Vec::new();
    let mut view = outer;
    // Down to the view with triggers for every action, or to the base table.
    let (table, only, scan) = loop {
        b.lock(view.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
        let mut actions = m.clauses.iter().map(|c| &c.action).filter(|a| !matches!(a, ir::MergeAction::DoNothing));
        if b.purpose.get() == Purpose::Read || actions.clone().all(|a| has_trigger(b, view.oid, a)) {
            let item = ir::TableRef::Table {
                name: ir::ObjectName(vec![view.schema.clone(), view.name.clone()]),
                alias: None,
                only: false,
                sample: None,
            };
            let top = Level::new(Scope::default());
            let (rel, _) = as_owners(b, &chain, || b.quietly(|| b.bind_from(std::slice::from_ref(&item), &Ctx::new(&top))))?;
            break (Arc::new(view_table(&view)), false, Some(rel));
        }
        if let Some(reason) = crate::views::not_updatable_reason(&view) {
            return Err(not_updatable(b, &view, m, reason));
        }
        if actions.any(|a| has_trigger(b, view.oid, a)) {
            return Err(SqlError::feature_not_supported(format!("cannot merge into view \"{}\"", view.name))
                .with_detail("MERGE is not supported for views with INSTEAD OF triggers for some actions but not all.")
                .with_hint(
                    "To enable merging into the view, either provide a full set of INSTEAD OF triggers or drop the existing INSTEAD OF triggers.",
                ));
        }
        let below = match from_item(&view) {
            Some((name, _, only)) => {
                let found = view.context.enter(|| b.catalog.find_relation(name))?;
                found.map(|r| (r, only))
            }
            None => None,
        };
        chain.push(Arc::clone(&view));
        match below {
            Some((Relation::Table(t), only)) if t.matview.is_none() => break (t, only, None),
            Some((Relation::View(v), _)) => view = v,
            _ => {
                let reason = "Views that do not select from a single table or view are not automatically updatable.";
                return Err(not_updatable(b, &view, m, reason));
            }
        }
    };
    // From the base table up: each view's row over the one below it.
    let mut levels = Vec::with_capacity(chain.len());
    let mut sources = Vec::with_capacity(chain.len());
    for (i, v) in chain.iter().enumerate().rev() {
        let below = chain.get(i + 1).map(|v| Arc::new(view_table(v)));
        let input = |q: &str| match &below {
            Some(v) => shown_scope(v, q),
            None if scan.is_some() => shown_scope(&table, q),
            None => target_scope(&table, q),
        };
        let bind = || b.quietly(|| v.context.enter(|| bind_level(b, v, input)));
        let (mut level, from) = as_owners(b, &chain[..=i], bind)?;
        // A view's CHECK OPTION reaches the views below it when CASCADED.
        level.checked =
            crate::views::check_mode(v).is_some() || chain[..i].iter().any(|outer| crate::views::check_mode(outer) == Some(true));
        levels.push(level);
        sources.insert(0, from);
    }
    let writes = m.clauses.iter().any(|c| matches!(c.action, ir::MergeAction::Insert { .. } | ir::MergeAction::Update(_)));
    if writes && let Some(i) = sources.iter().position(|s| s.iter().all(Result::is_err)) {
        return Err(not_updatable(b, &chain[i], m, "Views that have no updatable columns are not automatically updatable."));
    }
    let view = MergeView { levels, width: shown.columns.len() };
    Ok(ViewTarget { shown, table, only, scan, view, chain, sources })
}

/// The one table or view an automatically updatable view reads.
pub(super) fn from_item(view: &ViewDef) -> Option<(&ir::ObjectName, Option<&ir::TableAlias>, bool)> {
    let ir::SetExpr::Select(sel) = &view.query.body else { return None };
    let [ir::TableRef::Table { name, alias, only, .. }] = sel.from.as_slice() else { return None };
    Some((name, alias.as_ref(), *only))
}

/// `view`'s WHERE and select list over `input`, the scope of the relation it reads under the
/// name it gives it.
fn bind_level(b: &Binder, view: &ViewDef, input: impl Fn(&str) -> Scope) -> SqlResult<(ViewLevel, Vec<Source>)> {
    let (ir::SetExpr::Select(sel), Some((name, alias, _))) = (&view.query.body, from_item(view)) else {
        return Err(SqlError::internal("a view without a table is not updatable"));
    };
    let mut scope = input(alias.map_or(name.base(), |a| a.name.as_str()));
    match crate::stored_names::of_item(name, alias.map_or(&[], |a| &a.columns)) {
        Some(names) => {
            let row = scope.cols.iter().position(|c| c.system).unwrap_or(scope.cols.len());
            crate::stored_names::name_row(&mut scope.cols[..row], &names);
        }
        None => alias.map_or(Ok(()), |a| super::select::apply_column_aliases(&mut scope.cols, &a.columns, &a.name))?,
    }
    super::select::mark_aliased(&mut scope.cols, alias);
    let level = Level::new(scope);
    let ctx = Ctx::new(&level);
    let scope = &level.scope;
    let filter = sel.selection.as_ref().map(|w| b.bind_predicate(w, "WHERE", &ctx.with_clause(Clause::Where))).transpose()?;
    let list = ctx.with_clause(Clause::SelectList);
    let mut exprs = Vec::new();
    let mut sources: Vec<Source> = Vec::new();
    let source = |i: usize| if scope.cols[i].system { Err(SYSTEM) } else { Ok(i) };
    for item in &sel.projection {
        let columns = match item {
            ir::SelectItem::Wildcard => scope.star.clone(),
            ir::SelectItem::QualifiedWildcard(q) => scope.qualified_star(q.base()),
            ir::SelectItem::FieldStar(expr) => {
                for (field, ..) in b.bind_field_star(expr, &list)? {
                    exprs.push(field);
                    sources.push(Err(COMPUTED));
                }
                continue;
            }
            ir::SelectItem::Expr { expr, .. } => {
                exprs.push(b.bind_expr(expr, &list)?.0);
                sources.push(match expr {
                    ir::Expr::Column(parts) => {
                        let named = |c: &super::ScopeCol| !c.dropped && parts.last() == Some(&c.name);
                        scope.cols.iter().position(named).map_or(Err(WHOLE_ROW), source)
                    }
                    _ => Err(COMPUTED),
                });
                continue;
            }
        };
        for i in columns {
            exprs.push(b.column_expr(scope, i, 0)?);
            sources.push(source(i));
        }
    }
    exprs.truncate(view.columns.len());
    sources.truncate(view.columns.len());
    let barrier = crate::reloptions::bool_option(&view.reloptions, "security_barrier");
    Ok((ViewLevel { view: view.name.clone(), filter, checked: false, barrier, exprs }, sources))
}

impl ViewTarget {
    /// Runs `f` with row-level security as the base table's reader: the innermost view's owner.
    pub fn as_owner<T>(&self, b: &Binder, f: impl FnOnce() -> T) -> T {
        as_owners(b, &self.chain, f)
    }

    /// The views down to the target, outermost first.
    pub fn columns_by_view(&self) -> Vec<ViewColumns> {
        let below = |from: usize, slot: usize| {
            self.sources[from..].iter().try_fold(slot, |at, sources| sources.get(at).and_then(|s| s.as_ref().ok()).copied())
        };
        let level = |(i, view): (usize, &Arc<ViewDef>)| ViewColumns {
            view: Arc::clone(view),
            slots: (0..view.columns.len()).map(|slot| below(i, slot)).collect(),
            from_view: self.sources[i].iter().map(|s| s.is_ok() && i + 1 < self.chain.len()).collect(),
        };
        self.chain.iter().enumerate().map(level).collect()
    }

    /// The slot of the target that view column `slot` writes, or Postgres' error for a column
    /// some view on the way computes.
    pub fn target_slot(&self, slot: usize) -> SqlResult<usize> {
        let mut at = slot;
        for (view, sources) in self.chain.iter().zip(&self.sources) {
            at = match sources.get(at) {
                Some(Ok(below)) => *below,
                other => {
                    let column = view.columns.get(at).map_or("", String::as_str);
                    let reason = other.and_then(|s| s.err()).unwrap_or(COMPUTED);
                    let message = format!("cannot merge into column \"{column}\" of view \"{}\"", view.name);
                    return Err(SqlError::feature_not_supported(message).with_detail(reason));
                }
            };
        }
        Ok(at)
    }
}
