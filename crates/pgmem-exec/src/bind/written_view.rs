//! The columns of an automatically updatable view in the statement that writes through it. The
//! statement is bound on the base table, whose row it reads: a view column is an expression over
//! that row, bound where the column is read (Postgres' `ReplaceVarsFromTargetList`). The base
//! table's own columns cannot be named.

use super::dml::target_scope;
use super::merge_view::{as_owners, from_item};
use super::{Binder, Clause, Ctx, Level, Scope, ScopeCol};
use crate::plan::Expr;
use pgmem_catalog::{Catalog, Oid, Relation, TableDef, ViewDef};
use pgmem_ir as ir;
use pgmem_types::{SqlResult, Type};
use std::borrow::Cow;
use std::rc::Rc;
use std::sync::Arc;

/// While a statement is bound on the base table of the view it names.
pub(crate) struct WrittenView {
    /// The table written: the base table, or one of its inheritance tree.
    pub written: Oid,
    pub root: Arc<TableDef>,
    /// The view the statement names, and those between it and the base table, outermost first.
    pub chain: Vec<Arc<ViewDef>>,
    /// The view attnum of each column of the table written, 0 when the view does not show it.
    pub attnums: Vec<i16>,
    /// The columns of the view the statement names, and the base columns they are.
    pub columns: Vec<(String, Option<String>)>,
}

/// A view and the row it reads.
#[derive(Debug)]
pub struct Layer {
    view: Arc<ViewDef>,
    input: Scope,
}

/// What a view's select list has for a column.
#[derive(Clone, Debug)]
enum Source {
    /// The input's column in this slot.
    Slot(usize),
    Expr(ir::Expr),
    /// A field of a composite expression (`(expr).*`).
    Field(ir::Expr, usize),
}

/// A column of a view that is written through, in the scope of the statement on the base table.
#[derive(Clone, Debug)]
pub struct ViewColumn {
    layer: Rc<Layer>,
    source: Source,
    /// Where the base table's row starts in the statement's row.
    at: usize,
}

/// The views from `view` down to the base table, outermost first.
pub(super) fn chain(catalog: &Catalog, view: Arc<ViewDef>) -> Vec<Arc<ViewDef>> {
    let mut out = vec![view];
    while let Some(v) = out.last() {
        let below = from_item(v)
            .and_then(|(name, _, _)| pgmem_types::context::with_search_path(&v.search_path, || catalog.find_relation(name)).ok().flatten());
        let Some(Relation::View(below)) = below else { break };
        out.push(below);
    }
    out
}

impl Layer {
    /// The view's WHERE, bound over the base table's row.
    pub(super) fn bind_filter(&self, b: &Binder) -> SqlResult<Option<Expr>> {
        let ir::SetExpr::Select(sel) = &self.view.query.body else { return Ok(None) };
        let Some(filter) = &sel.selection else { return Ok(None) };
        let level = Level::new(self.input.clone());
        let ctx = Ctx::new(&level).with_clause(Clause::Where);
        pgmem_types::context::with_search_path(&self.view.search_path, || b.bind_predicate(filter, "WHERE", &ctx)).map(Some)
    }

    /// The view's select list, one item per column.
    fn sources(&self, b: &Binder) -> SqlResult<Vec<Source>> {
        let ir::SetExpr::Select(sel) = &self.view.query.body else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        for item in &sel.projection {
            match item {
                ir::SelectItem::Wildcard | ir::SelectItem::QualifiedWildcard(_) => {
                    out.extend(self.input.star.iter().map(|&i| Source::Slot(i)));
                }
                ir::SelectItem::Expr { expr, .. } => out.push(Source::Expr(expr.clone())),
                ir::SelectItem::FieldStar(expr) => {
                    let fields = self.bind(b, |ctx| {
                        let (e, t) = b.bind_expr(expr, ctx)?;
                        super::expr::expand_fields(e, &t)
                    })?;
                    out.extend((0..fields.len()).map(|n| Source::Field(expr.clone(), n)));
                }
            }
        }
        Ok(out)
    }

    /// Runs `f`, which binds something of the view's select list, as the view does.
    fn bind<T>(&self, b: &Binder, f: impl FnOnce(&Ctx) -> SqlResult<T>) -> SqlResult<T> {
        let level = Level::new(self.input.clone());
        let ctx = Ctx::new(&level).with_clause(Clause::SelectList);
        // The statement's own expression goes on with its collation.
        let collations = (b.collation.get(), b.last_collation.get());
        let bound =
            b.as_view_owner(&self.view, || b.quietly(|| pgmem_types::context::with_search_path(&self.view.search_path, || f(&ctx))));
        b.collation.set(collations.0);
        b.last_collation.set(collations.1);
        bound
    }

    /// The view's columns, read as `qualifier`, for a scope in which the base table's row starts
    /// at `at`.
    fn columns(self: &Rc<Self>, b: &Binder, qualifier: &str, at: usize) -> SqlResult<Vec<ScopeCol>> {
        let shown = self.view.columns.iter().zip(&self.view.column_types).zip(1i16..);
        let columns = shown.zip(self.sources(b)?).map(|(((name, (ty, typmod)), attnum), source)| {
            let mut c = ScopeCol::new(Some(qualifier.to_owned()), name.clone(), ty.clone());
            c.typmod = *typmod;
            c.table_oid = self.view.oid;
            c.attnum = attnum;
            c.perm = Some((self.view.oid, attnum));
            c.view_column = Some(ViewColumn { layer: Rc::clone(self), source, at });
            c
        });
        Ok(columns.collect())
    }
}

impl WrittenView {
    /// The views over a row of `table`, the base table or one of its inheritance tree, innermost
    /// first.
    pub(super) fn layers(&self, b: &Binder, table: &TableDef) -> SqlResult<Vec<Rc<Layer>>> {
        let mut out: Vec<Rc<Layer>> = Vec::with_capacity(self.chain.len());
        for view in self.chain.iter().rev() {
            let Some((name, alias, _)) = from_item(view) else { break };
            let qualifier = alias.map_or(name.base(), |a| a.name.as_str());
            let mut input = match out.last() {
                Some(below) => Scope::from_cols(below.columns(b, qualifier, 0)?),
                None => self.base_scope(table, qualifier, view),
            };
            for (alias, &i) in alias.iter().flat_map(|a| &a.columns).zip(&input.star) {
                input.cols[i].name.clone_from(alias);
            }
            out.push(Rc::new(Layer { view: Arc::clone(view), input }));
        }
        Ok(out)
    }

    /// The row of `table` with the columns of the base table that `view` can see, in its order.
    fn base_scope(&self, table: &TableDef, qualifier: &str, view: &ViewDef) -> Scope {
        let mut scope = target_scope(table, qualifier);
        // A `*` stands for no column added since the view was created.
        let seen = view.columns_seen.iter().find(|(oid, _)| *oid == self.root.oid).map_or(usize::MAX, |(_, n)| *n);
        let columns = self.root.live_columns().filter(|(i, _)| *i < seen);
        scope.star = columns.filter_map(|(_, c)| table.column_index(&c.name)).collect();
        scope
    }

    /// `f` with row-level security as inside the views down to number `n` from the innermost.
    pub(super) fn as_owner<T>(&self, b: &Binder, n: usize, f: impl FnOnce() -> T) -> T {
        as_owners(b, &self.chain[..self.chain.len() - n], f)
    }
}

impl Binder<'_> {
    /// The WHERE clause `selection` of a statement on `table`, read as `qualifier`, for partition
    /// pruning, which knows that table's columns: those of the view it is written through are named as
    /// the base table's, and a name that only the base table has stands for something else.
    pub(super) fn pruning_selection<'e>(
        &self,
        table: &TableDef,
        qualifier: &str,
        selection: Option<&'e ir::Expr>,
    ) -> Option<Cow<'e, ir::Expr>> {
        let written = self.written_view.borrow().clone();
        let Some(written) = written.filter(|w| table.oid == w.written) else { return selection.map(Cow::Borrowed) };
        let mut out = selection?.clone();
        out.walk_mut(&mut |e| {
            let ir::Expr::Column(parts) = e else { return };
            let name = match parts.as_slice() {
                [name] => name,
                [q, name] if q == qualifier => name,
                _ => return,
            };
            match written.columns.iter().find(|(n, _)| n == name) {
                Some((_, Some(base))) => *parts = vec![qualifier.to_owned(), base.clone()],
                None if table.column(name).is_none() => {}
                // Computed by the view, or an argument named like a column it hides.
                _ => *parts = vec![String::new()],
            }
        });
        Some(Cow::Owned(out))
    }

    /// Names the DML target, whose row of `table` starts at `at` in `scope`, by the columns of the
    /// view the statement is written through, if any. They go after the columns of the rows, and
    /// the target's own cannot be named then.
    pub(super) fn show_view(&self, scope: &mut Scope, table: &TableDef, qualifier: &str, at: usize) -> SqlResult<()> {
        let written = self.written_view.borrow().clone();
        let Some(written) = written.filter(|w| table.oid == w.written || table.oid == w.root.oid) else { return Ok(()) };
        let Some(outer) = written.layers(self, table)?.pop() else { return Ok(()) };
        let (mut unnamed, mut unread) = (false, false);
        let own = |c: &ScopeCol| c.view_column.is_none() && c.qualifier.as_deref() == Some(qualifier);
        let end = at + table.columns.len() + super::SYSTEM_COLUMNS.len();
        for c in scope.cols.iter_mut().take(end).skip(at).filter(|c| own(c)) {
            unnamed = c.hidden_unqualified;
            unread |= c.perm.is_none() && !c.system;
            c.dropped = true;
        }
        let first = scope.cols.len();
        let mut star: Vec<usize> = Vec::new();
        for mut c in outer.columns(self, qualifier, at)? {
            c.hidden_unqualified = unnamed;
            if unread {
                c.perm = None;
            }
            if !unnamed {
                star.push(scope.cols.len());
            }
            scope.cols.push(c);
        }
        let others = scope.star.iter().copied().filter(|&i| i < at || (i >= end && i < first));
        star.extend(others);
        scope.star = star;
        Ok(())
    }

    /// What view column `c` is for the statement whose level is `depth` out, and its collation.
    pub(super) fn bind_view_column(&self, c: &ViewColumn, ty: &Type, depth: usize) -> SqlResult<(Expr, Option<Oid>)> {
        let layer = &c.layer;
        let (e, collation) = layer.bind(self, |ctx| {
            let (e, t, collation) = match &c.source {
                Source::Slot(i) => {
                    let col = &layer.input.cols[*i];
                    match &col.view_column {
                        Some(below) => {
                            let (e, collation) = self.bind_view_column(below, &col.ty, 0)?;
                            (e, col.ty.clone(), collation)
                        }
                        None => (self.column_expr(&layer.input, *i, 0)?, col.ty.clone(), col.collation),
                    }
                }
                Source::Expr(e) => {
                    let ((e, t), collation) = self.bind_with_collation(e, ctx)?;
                    (e, t, collation.of_output())
                }
                Source::Field(e, n) => {
                    let (e, t) = self.bind_expr(e, ctx)?;
                    let mut fields = super::expr::expand_fields(e, &t)?;
                    let (e, _, t) = fields.swap_remove(*n);
                    (e, t, None)
                }
            };
            Ok((super::coerce(self, e, &t, ty, crate::cast::CoercionContext::Implicit)?, collation))
        })?;
        if depth == 0 && c.at == 0 {
            return Ok((e, collation));
        }
        let moved = super::sublink::rewrite_expr(e, 0, &mut |x, k| {
            Ok(match x {
                Expr::Col(i) if k == 0 && depth == 0 => Some(Expr::Col(i + c.at)),
                Expr::Col(i) if k == 0 => Some(Expr::Outer { depth, idx: i + c.at }),
                Expr::Outer { depth: d, idx } if *d == k && k > 0 => Some(Expr::Outer { depth: k + depth, idx: idx + c.at }),
                _ => None,
            })
        })?;
        Ok((moved, collation))
    }
}
