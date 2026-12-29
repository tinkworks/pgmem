//! Whether what a transaction defined still holds after its DDL is merged with DDL committed meanwhile
//! (`Txn::refreshed_catalog`). pgmem keeps expressions as text-like trees, so a label, an attribute or
//! the number of attributes a constant was written with may be gone from the merged catalog, and the name
//! of a label or attribute may be another one's there. Each new or changed definition is bound there once
//! more: if it binds, with the result columns, enum values and attributes it had, the merged catalog is the
//! one that running it after the other transaction gives.

use crate::bind::dml::physical_scope;
use crate::bind::select::check_constants;
use crate::bind::{Attributes, Binder, Clause, Ctx, Level, Purpose, Scope, coerce_assignment, in_body};
use crate::enum_labels::{constants_stay, reused_labels};
use crate::functions::{bind_statement, standard_arguments};
use crate::plan::OutCol;
use crate::stored_exprs::Stored;
use pgmem_catalog::{Catalog, ConstraintKind, FuncReturn, FunctionDef, Oid, PartitionKeyPart, PolicyDef, TableDef, TypeDef, TypeDefKind};
use pgmem_ir::{self as ir, Statement};
use pgmem_types::context::{self, Context, with_search_path};
use pgmem_types::usertype::Registry;
use pgmem_types::{SqlResult, Type};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// A result column: its name, type and type modifier.
type Column = (String, Type, i32);

/// The object (or the part of one with an OID of its own) and the place of the expression in it.
type Place = (Oid, usize);

/// Whether every definition of `side` that `base` does not have, and that is valid there, is so in
/// `merged`, with the same result columns, the same enum values in its constants, and the same attributes
/// under the names it has for them. What one side renamed has the new names in both
/// (`follow_names`).
pub(crate) fn still_valid(base: &Catalog, side: &Catalog, merged: &Catalog) -> bool {
    let new = side.definitions_since(base);
    let reused = reused_labels(side, merged);
    let labels = (!reused.is_empty()).then(|| Labels { reused, types: crate::usertypes::registry(merged, &HashSet::new()) });
    let (before, after) = (Definitions::bound(&new, side, labels), Definitions::bound(&new, merged, None));
    let same_attribute = |(name, id)| after.attributes.get(name).is_none_or(|now| now == id);
    if before.other_values || !before.attributes.iter().all(same_attribute) {
        return false;
    }
    before.columns.iter().all(|(place, had)| match (had, after.columns.get(place)) {
        (None, _) => true,
        (Some(had), Some(Some(has))) => keeps_columns(had, has),
        (Some(_), _) => false,
    })
}

/// Whether every definition of `side` that `base` does not have means the same in `followed`, which is `side` with
/// attributes and columns renamed: the same result columns, and the same attributes by their numbers.
pub(crate) fn means_the_same(base: &Catalog, side: &Catalog, followed: &Catalog) -> bool {
    let new = side.definitions_since(base);
    let (before, after) = (Definitions::bound(&new, side, None), Definitions::bound(&new, followed, None));
    before.columns.iter().all(|(place, columns)| {
        // One that does not bind is no worse off.
        columns.is_none() || (after.columns.get(place) == Some(columns) && after.reads.get(place) == before.reads.get(place))
    })
}

/// The context stored definitions bind in with `catalog`.
pub(crate) fn enter_types_of(catalog: &Catalog) -> context::Guard {
    let mut search_path = context::search_path();
    // Who runs the statement does not matter to what others stored.
    search_path.no_usage.clear();
    let types = crate::usertypes::registry(catalog, &HashSet::new());
    context::enter(Context { types, search_path, ..context::current() })
}

/// Whether a query whose columns were `had` can stay as it is stored now that they are `has`. It may show
/// more of them at the end (`(x).*` after an attribute was added): those are not columns of the view.
/// One of another name in the place of one that is gone is taken for that one, renamed.
fn keeps_columns(had: &[Column], has: &[Column]) -> bool {
    let named = |columns: &[Column], name: &str| columns.iter().any(|(n, ..)| n == name);
    had.len() <= has.len()
        && had.iter().zip(has).all(|((name, ty, typmod), (now, now_ty, now_typmod))| {
            let renamed = !named(has, name) && !named(had, now);
            ty == now_ty && typmod == now_typmod && (name == now || renamed)
        })
}

/// Enum labels that stand for another value in the merged catalog, and its types.
struct Labels {
    reused: Vec<String>,
    types: Arc<Registry>,
}

struct Definitions {
    /// The result columns of each definition, or None for one that does not bind.
    columns: BTreeMap<Place, Option<Vec<Column>>>,
    labels: Option<Labels>,
    /// Whether a constant is another value with the types of `labels`.
    other_values: bool,
    /// The attributes the definitions name.
    attributes: Attributes,
    /// Their types and numbers for each definition.
    reads: BTreeMap<Place, BTreeSet<(Oid, u32)>>,
}

impl Definitions {
    /// Those `new` has, as they are in `catalog`. Their constants are compared if `labels` are given.
    fn bound(new: &Catalog, catalog: &Catalog, labels: Option<Labels>) -> Definitions {
        let _guard = enter_types_of(catalog);
        let mut out =
            Definitions { columns: BTreeMap::new(), labels, other_values: false, attributes: Attributes::new(), reads: BTreeMap::new() };
        for t in new.tables().filter_map(|t| catalog.table_by_oid(t.oid)) {
            out.table(catalog, t);
        }
        for v in catalog.views().filter(|v| new.views().any(|n| n.oid == v.oid)) {
            out.query(catalog, (v.oid, 0), &v.query, &v.search_path);
        }
        for t in new.types().filter_map(|t| catalog.type_by_oid(t.oid)) {
            out.domain(catalog, t);
        }
        for f in new.functions().filter_map(|f| catalog.function_by_oid(f.oid)) {
            out.function(catalog, f);
        }
        for p in new.policies().filter_map(|p| catalog.policy_by_oid(p.oid)) {
            out.policy(catalog, p);
        }
        for r in new.rules().filter_map(|r| catalog.rule_by_oid(r.oid)) {
            let Some(table) = crate::rules::event_table(catalog, r.table) else { continue };
            let body = crate::rules::body(r);
            out.add(catalog, (r.oid, 0), &body, &[], |b, body| r.in_context(|| crate::rules::bind_body(b, &table, body)));
        }
        for s in new.statistics().filter_map(|s| catalog.statistics_by_oid(s.oid)) {
            let Some(table) = catalog.table_by_oid(s.table) else { continue };
            for (i, e) in s.exprs.iter().enumerate() {
                out.over_table(catalog, (s.oid, i), e, table);
            }
        }
        for t in catalog.triggers().filter(|t| new.triggers().any(|n| n.oid == t.oid)) {
            let (Some(when), Some(table)) = (&t.when, catalog.table_by_oid(t.table)) else { continue };
            let mut scope = physical_scope(table, "new");
            scope.cols.extend(physical_scope(table, "old").cols);
            out.expr(catalog, (t.oid, 0), when, scope, None);
        }
        out
    }

    /// `stored`, which `bind` binds with parameters of the types `params`.
    fn add<S: Stored>(
        &mut self,
        catalog: &Catalog,
        place: Place,
        stored: &S,
        params: &[Type],
        bind: impl Fn(&Binder, &S) -> SqlResult<()>,
    ) {
        self.add_columns(catalog, place, stored, params, |b, s| bind(b, s).map(|()| Vec::new()));
    }

    fn add_columns<S: Stored>(
        &mut self,
        catalog: &Catalog,
        place: Place,
        stored: &S,
        params: &[Type],
        bind: impl Fn(&Binder, &S) -> SqlResult<Vec<OutCol>>,
    ) {
        let mut b = Binder::new(catalog, params);
        b.checks_constants = true;
        b.attributes.replace(Some(Attributes::new()));
        let columns = b.quietly(|| bind(&b, stored)).ok();
        let attributes = b.attributes.take().unwrap_or_default();
        self.reads.insert(place, attributes.iter().map(|((ty, _), id)| (*ty, *id)).collect());
        self.attributes.extend(attributes);
        if let Some(Labels { reused, types }) = self.labels.as_ref().filter(|_| columns.is_some()) {
            self.other_values |= !constants_stay(catalog, stored, params, reused, types, |b, s| bind(b, s).map(drop));
        }
        self.columns.insert(place, columns.map(|c| c.into_iter().map(|c| (c.name, c.ty, c.typmod)).collect()));
    }

    /// An expression, converted to `target` when that is given.
    fn expr(&mut self, catalog: &Catalog, place: Place, e: &ir::Expr, scope: Scope, target: Option<(&Type, i32)>) {
        let level = Level::new(scope);
        self.add(catalog, place, e, &[], |b, e| {
            let (bound, t) = b.bind_expr(e, &Ctx::new(&level).with_clause(Clause::Check))?;
            match target {
                Some((ty, typmod)) => coerce_assignment(b, bound, &t, ty, typmod, "").map(drop),
                None => Ok(()),
            }
        });
    }

    fn over_table(&mut self, catalog: &Catalog, place: Place, e: &ir::Expr, table: &TableDef) {
        self.expr(catalog, place, e, physical_scope(table, &table.name), None);
    }

    fn query(&mut self, catalog: &Catalog, place: Place, q: &ir::Query, search_path: &[String]) {
        let top = Level::new(Scope::default());
        self.add_columns(catalog, place, q, &[], |b, q| with_search_path(search_path, || Ok(b.bind_query(q, &Ctx::new(&top))?.columns)));
    }

    fn table(&mut self, catalog: &Catalog, table: &TableDef) {
        for (slot, c) in table.live_columns() {
            let target = Some((&c.ty, c.typmod));
            if let Some(e) = c.written_default() {
                self.expr(catalog, (table.oid, 2 * slot), e, Scope::default(), target);
            }
            if let Some(e) = &c.generated {
                self.expr(catalog, (table.oid, 2 * slot + 1), e, physical_scope(table, &table.name), target);
            }
        }
        for c in &table.constraints {
            match &c.kind {
                ConstraintKind::Check { expr } => self.over_table(catalog, (c.oid, 0), expr, table),
                ConstraintKind::Exclude { elements, predicate, .. } => {
                    for (i, e) in elements.iter().map(|(e, _)| e).chain(predicate).enumerate() {
                        self.over_table(catalog, (c.oid, i), e, table);
                    }
                }
                _ => {}
            }
        }
        for index in &table.indexes {
            for (i, e) in index.exprs.iter().chain(&index.predicate).enumerate() {
                self.over_table(catalog, (index.oid, i), e, table);
            }
        }
        if let Some(m) = &table.matview {
            self.query(catalog, (table.oid, usize::MAX), &m.query, &m.search_path);
        }
        for (i, part) in catalog.partition_key(table.oid).iter().flat_map(|k| &k.parts).enumerate() {
            if let PartitionKeyPart::Expr(e) = part {
                self.over_table(catalog, (table.oid, 2 * table.columns.len() + i), e, table);
            }
        }
    }

    fn domain(&mut self, catalog: &Catalog, t: &TypeDef) {
        let TypeDefKind::Domain { base, typmod, default, checks, .. } = &t.kind else { return };
        if let Some(e) = default {
            self.expr(catalog, (t.oid, 0), e, Scope::default(), Some((base, *typmod)));
        }
        for (i, c) in checks.iter().enumerate() {
            self.add(catalog, (t.oid, i + 1), &c.expr, &[], |b, e| b.bind_domain_check(e, base).map(drop));
        }
    }

    fn function(&mut self, catalog: &Catalog, f: &FunctionDef) {
        for (i, a) in f.args.iter().enumerate() {
            if let Some(e) = &a.default {
                self.expr(catalog, (f.oid, i), e, Scope::default(), Some((&a.ty, -1)));
            }
        }
        let Some(body) = &f.sql_body else { return };
        let (arguments, types) = standard_arguments(f);
        let last = body.statements.len().saturating_sub(1);
        for (i, s) in body.statements.iter().enumerate() {
            let bind = |b: &Binder, s: &Statement| {
                with_search_path(&body.search_path, || if i == last { returns(b, s, &f.ret) } else { bind_statement(b, s, Purpose::Read) })
            };
            // A binder takes the names of the arguments when it is made.
            in_body(Some(Rc::clone(&arguments)), || self.add(catalog, (f.oid, f.args.len() + i), s, &types, bind));
        }
    }

    fn policy(&mut self, catalog: &Catalog, p: &PolicyDef) {
        let Some(table) = catalog.table_by_oid(p.table) else { return };
        let level = Level::new(physical_scope(table, &table.name));
        for (i, e) in [&p.using, &p.with_check].into_iter().enumerate() {
            let Some(e) = e else { continue };
            let ctx = Ctx::new(&level).with_clause(Clause::Policy);
            self.add(catalog, (p.oid, i), &e.expr, &[], |b, x| e.in_context(|| b.bind_predicate(x, "POLICY", &ctx)).map(drop));
        }
    }
}

/// Binds the statement whose rows a function returns. A string or `ROW` among them is converted to the
/// result type only when the function runs, so that is tried here.
fn returns(b: &Binder, s: &Statement, ret: &FuncReturn) -> SqlResult<()> {
    let query = if let Statement::Query(q) = s { Some(q) } else { None };
    let Some(q) = query.filter(|_| crate::statement::leading_with(s).is_none()) else {
        return bind_statement(b, s, Purpose::Read);
    };
    b.purpose.set(Purpose::Read);
    let top = Level::new(Scope::default());
    let bound = b.bind_query(q, &Ctx::new(&top))?;
    let targets: Vec<Type> = match ret {
        FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => vec![t.clone()],
        FuncReturn::Table(columns) => columns.iter().map(|(_, t)| t.clone()).collect(),
        FuncReturn::EventTrigger | FuncReturn::None => return Ok(()),
    };
    if targets.len() != bound.columns.len() {
        return Ok(());
    }
    let types: Vec<Type> = bound.columns.into_iter().map(|c| c.ty).collect();
    check_constants(b, &bound.rel, &types, &targets)
}

/// Whether a `ROW` that the last statement of a new function returns fits the function's composite type
/// (`check_sql_fn_retval`).
pub(crate) fn check_returned_row(b: &Binder, s: &Statement, ret: &FuncReturn) -> SqlResult<()> {
    let (Statement::Query(q), FuncReturn::Scalar(ty) | FuncReturn::SetOf(ty)) = (s, ret) else { return Ok(()) };
    if !matches!(ty.base(), Type::Composite(_)) || crate::statement::leading_with(s).is_some() {
        return Ok(());
    }
    let top = Level::new(Scope::default());
    // Its own errors are those of the body, which were reported.
    match b.bind_query(q, &Ctx::new(&top)) {
        Ok(bound) if matches!(bound.columns.as_slice(), [c] if c.ty == Type::Record) => {
            check_constants(b, &bound.rel, &[Type::Record], std::slice::from_ref(ty))
        }
        _ => Ok(()),
    }
}
