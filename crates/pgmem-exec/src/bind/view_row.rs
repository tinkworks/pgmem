//! The row of an automatically updatable view that an INSERT, UPDATE or DELETE names (`rewriteTargetView`). The
//! statement runs on the base table; each column of the view stands for its expression over that table's row
//! ([`ScopeCol::stands_for`]).

use super::dml::target_scope;
use super::sublink::rewrite_expr;
use super::{Binder, Clause, Ctx, Level, SYSTEM_COLUMNS, Scope, ScopeCol};
use crate::plan::Expr;
use crate::stored_names;
use pgmem_catalog::{Oid, TableDef, ViewDef};
use pgmem_ir as ir;
use pgmem_types::{SqlResult, Type};
use std::sync::Arc;

/// A view as a statement's target.
#[derive(Clone, Debug)]
pub(crate) struct TargetView {
    /// The table written.
    pub base: Oid,
    pub view: Oid,
    /// The view's attribute number of each of the table's columns, 0 when it does not show it.
    pub attnums: Vec<i16>,
    /// The view's row, over the table's row and its system columns.
    pub cols: Vec<ScopeCol>,
}

/// A view on the way to the base table.
pub(super) struct ViewStep<'a> {
    pub view: &'a Arc<ViewDef>,
    /// A CHECK OPTION makes new rows satisfy its WHERE.
    pub checked: bool,
}

/// What views show of a table's row.
pub(super) struct ViewRow {
    /// The columns of the outermost one.
    pub cols: Vec<ScopeCol>,
    /// The WHERE clauses, innermost first: the view's name, the condition, whether new rows must satisfy it.
    pub filters: Vec<(String, Expr, bool)>,
}

/// `e`, over the row of its query, for a place `depth` queries further in, where column `i` of that row is
/// `at(i)`.
fn placed(e: &Expr, depth: usize, at: impl Fn(usize) -> usize) -> SqlResult<Expr> {
    rewrite_expr(e.clone(), 0, &mut |x, k| {
        Ok(match x {
            Expr::Col(i) if k == 0 => Some(if depth == 0 { Expr::Col(at(*i)) } else { Expr::Outer { depth, idx: at(*i) } }),
            Expr::Outer { depth: d, idx } if k > 0 && *d == k => Some(Expr::Outer { depth: k + depth, idx: at(*idx) }),
            _ => None,
        })
    })
}

impl ScopeCol {
    /// What a reference to this column from `depth` queries further in reads, for one that stands for an
    /// expression.
    pub(super) fn stood_for(&self, depth: usize) -> Option<SqlResult<Expr>> {
        let e = self.stands_for.as_ref()?;
        Some(if depth == 0 { Ok((**e).clone()) } else { placed(e, depth, |i| i) })
    }

    /// The column, under `qualifier`, of the row whose column `i` is `at(i)`. With `present`, a column that is
    /// NULL when there is no such row, neither is this one's value.
    pub(super) fn of_row(&self, qualifier: &str, at: impl Fn(usize) -> usize, present: Option<usize>) -> SqlResult<ScopeCol> {
        let mut c = self.clone();
        c.qualifier = Some(qualifier.to_owned());
        if let Some(e) = &self.stands_for {
            let e = placed(e, 0, at)?;
            c.stands_for = Some(Arc::new(match present {
                Some(row) if !matches!(e, Expr::Col(_)) => Expr::Case {
                    operand: None,
                    whens: vec![(Expr::IsNull { expr: Box::new(Expr::Col(row)), negated: true }, e)],
                    else_result: None,
                },
                _ => e,
            }));
        }
        Ok(c)
    }

    /// Whether the column's expression reads one of its row from `width` on.
    pub(super) fn reads_from(&self, width: usize) -> bool {
        let mut found = false;
        if let Some(e) = &self.stands_for {
            // The visitor never fails.
            let _ = rewrite_expr((**e).clone(), 0, &mut |x, k| {
                found |= match x {
                    Expr::Col(i) => k == 0 && *i >= width,
                    Expr::Outer { depth, idx } => k > 0 && *depth == k && *idx >= width,
                    _ => false,
                };
                Ok(None)
            });
        }
        found
    }
}

impl Scope {
    /// How many of the columns are those of a row: the ones that stand for expressions follow them.
    pub(super) fn row_width(&self) -> usize {
        self.cols.iter().position(|c| c.stands_for.is_some()).unwrap_or(self.cols.len())
    }

    /// The column that `parts` name here, if one that stands for an expression.
    pub(super) fn view_column(&self, parts: &[String]) -> Option<&ScopeCol> {
        let (name, qualifier) = match parts {
            [n] => (n, None),
            [.., q, n] => (n, Some(q)),
            [] => return None,
        };
        let named = |c: &&ScopeCol| {
            c.stands_for.is_some()
                && !c.dropped
                && c.name == *name
                && qualifier.map_or(!c.hidden_unqualified, |q| c.qualifier.as_ref() == Some(q))
        };
        self.cols.iter().find(named)
    }
}

/// The columns of `root` in the row of `table`, that table or a child of it, and the system columns.
fn table_row(b: &Binder, root: &TableDef, table: &TableDef, row: &Scope) -> SqlResult<Vec<ScopeCol>> {
    let slots = root.live_columns().filter_map(|(slot, c)| Some((Some((slot, c)), table.column_index(&c.name)?)));
    let system = (0..SYSTEM_COLUMNS.len()).map(|i| (None, table.columns.len() + i));
    slots
        .chain(system)
        .map(|(own, at)| {
            let mut c = row.cols[at].clone();
            c.stands_for = Some(Arc::new(b.column_expr(row, at, 0)?));
            (c.generated, c.perm) = (None, None);
            if let Some((slot, def)) = own {
                c.name.clone_from(&def.name);
                c.table_oid = root.oid;
                c.attnum = i16::try_from(slot + 1).unwrap_or(i16::MAX);
            }
            Ok(c)
        })
        .collect()
}

/// The place in the row of its relation of a column that is no system column.
fn place(c: &ScopeCol) -> usize {
    usize::from(c.attnum.unsigned_abs()).saturating_sub(1)
}

/// Calls `cols`, those of a relation, what the FROM item of `view` that reads it does.
fn name_input(cols: &mut [ScopeCol], name: &ir::ObjectName, alias: Option<&ir::TableAlias>) {
    let aliases = alias.map_or(&[][..], |a| &a.columns);
    let own = cols.iter_mut().filter(|c| !c.system);
    match stored_names::of_item(name, aliases) {
        Some(names) => own.for_each(|c| c.name = stored_names::name_in(&names, place(c))),
        None => own.zip(aliases).for_each(|(c, a)| c.name.clone_from(a)),
    }
    let qualifier = alias.map_or(name.base(), |a| a.name.as_str());
    cols.iter_mut().for_each(|c| c.qualifier = Some(qualifier.to_owned()));
}

/// Binds what `steps`, outermost first, show of the row of `table`: the base table `root`, or a child of it. None
/// when a view returns a set, which makes it not updatable.
pub(super) fn bind(b: &Binder, steps: &[ViewStep], root: &TableDef, table: &TableDef) -> SqlResult<Option<ViewRow>> {
    let row = target_scope(table, &table.name);
    let mut cols = table_row(b, root, table, &row)?;
    let hidden: Vec<ScopeCol> = row.cols.into_iter().map(|c| ScopeCol { dropped: true, generated: None, ..c }).collect();
    let mut filters = Vec::new();
    let chain: Vec<Arc<ViewDef>> = steps.iter().map(|s| Arc::clone(s.view)).collect();
    let attributes = b.attributes.take();
    let bound = (|| {
        for (i, step) in steps.iter().enumerate().rev() {
            let level = |cols| bind_step(b, step.view, &hidden, cols);
            // A view's own conditions and expressions run with its owner's privileges.
            let bound = super::merge_view::as_owners(b, &chain[..=i], || {
                b.quietly(|| pgmem_types::context::with_search_path(&step.view.search_path, || level(cols)))
            })?;
            let Some((shown, filter)) = bound else { return Ok(None) };
            cols = shown;
            filters.extend(filter.map(|f| (step.view.name.clone(), f, step.checked)));
        }
        Ok(Some(ViewRow { cols, filters }))
    })();
    b.attributes.replace(attributes);
    bound
}

/// The columns of `view` and its WHERE, over the columns `input` of the relation it reads.
#[allow(clippy::type_complexity)]
fn bind_step(
    b: &Binder,
    view: &ViewDef,
    hidden: &[ScopeCol],
    mut input: Vec<ScopeCol>,
) -> SqlResult<Option<(Vec<ScopeCol>, Option<Expr>)>> {
    let (ir::SetExpr::Select(sel), Some((name, alias, _))) = (&view.query.body, super::merge_view::from_item(view)) else {
        return Err(pgmem_types::SqlError::internal("a view without a table is not updatable"));
    };
    // The row's own columns come first, also to have the FROM item of a relation without columns.
    let row = input.len()..input.len() + hidden.len();
    input.extend(hidden.iter().cloned());
    name_input(&mut input, name, alias);
    input.rotate_left(row.start);
    let level = Level::new(Scope::from_cols(input));
    let ctx = Ctx::new(&level);
    let scope = &level.scope;
    let filter = sel.selection.as_ref().map(|w| b.bind_predicate(w, "WHERE", &ctx.with_clause(Clause::Where))).transpose()?;
    let list = ctx.with_clause(Clause::SelectList);
    let mut row: Vec<(Expr, Option<Oid>)> = Vec::new();
    for item in &sel.projection {
        let columns = match item {
            ir::SelectItem::Wildcard => scope.star.clone(),
            ir::SelectItem::QualifiedWildcard(q) => scope.qualified_star(q.base()),
            ir::SelectItem::FieldStar(expr) => {
                let (e, t) = b.bind_expr(expr, &list)?;
                row.extend(super::expr::expand_fields(b, e, &t)?.into_iter().map(|(field, _, _)| (field, None)));
                continue;
            }
            ir::SelectItem::Expr { expr, .. } => {
                let ((e, _), collation) = b.bind_with_collation(expr, &list)?;
                row.push((e, collation.of_output()));
                continue;
            }
        };
        for i in columns {
            row.push((b.column_expr(scope, i, 0)?, scope.cols[i].collation));
        }
    }
    let mut returns_set = false;
    row.iter().for_each(|(e, _)| e.walk(&mut |x| returns_set |= matches!(x, Expr::SrfCall { .. })));
    if returns_set {
        return Ok(None);
    }
    let shown = view.columns.iter().zip(&view.column_types).zip(row).zip(1i16..);
    let cols = shown.map(|(((name, (ty, typmod)), (e, collation)), attnum)| {
        let ty = if *ty == Type::Unknown { Type::Text } else { ty.clone() };
        let mut c = ScopeCol::new(None, name.clone(), ty);
        (c.typmod, c.collation, c.table_oid, c.attnum) = (*typmod, collation, view.oid, attnum);
        c.stands_for = Some(Arc::new(e));
        c
    });
    Ok(Some((cols.collect(), filter)))
}

impl TargetView {
    /// The view's row for the statement that names it as `name`.
    pub(super) fn shown(mut cols: Vec<ScopeCol>, name: &ir::ObjectName) -> Vec<ScopeCol> {
        for c in &mut cols {
            if let Some(names) = name.stored_columns() {
                c.name = stored_names::name_in(names, place(c));
            }
            c.perm = Some((c.table_oid, c.attnum));
        }
        cols
    }
}

impl Binder<'_> {
    /// `scope`, whose first `width` columns are the target's row under `qualifier`: when the statement names a view of
    /// the target, that one's columns instead. They come last, so those of the row keep their places.
    pub(super) fn show_target(&self, mut scope: Scope, table: &TableDef, qualifier: &str, width: usize) -> Scope {
        let target = self.target_view.borrow();
        let Some(target) = target.as_ref().filter(|t| t.base == table.oid) else { return scope };
        for c in &mut scope.cols[..width] {
            // The view has none of them.
            c.dropped = true;
        }
        let first = scope.cols.len();
        scope.cols.extend(target.cols.iter().map(|c| ScopeCol { qualifier: Some(qualifier.to_owned()), ..c.clone() }));
        let shown = (first..scope.cols.len()).filter(|i| !stored_names::is_unseen(&scope.cols[*i].name));
        let star = shown.chain(scope.star.iter().copied().filter(|i| *i >= width)).collect();
        scope.star = star;
        scope
    }

    /// Whether the statement names a view of its target `table`.
    pub(super) fn through_view(&self, table: &TableDef) -> bool {
        self.target_view.borrow().as_ref().is_some_and(|t| t.base == table.oid)
    }
}
