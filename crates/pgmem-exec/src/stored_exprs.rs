//! Every expression and query the catalog stores, with how each binds where it is used: what a
//! change to a type rewrites in them ([`changes`], [`store`]).

use crate::bind::dml::physical_scope;
use crate::bind::{self, Binder, Clause, Ctx, Level, Scope};
use crate::policy_refs::RuleBody;
use pgmem_catalog::{
    Catalog, ConstraintKind, FunctionDef, PartitionKey, PartitionKeyPart, PolicyDef, QualName, RuleDef, SqlBody, StatisticsDef, TableDef,
    TriggerDef, TypeDef, TypeDefKind, ViewDef,
};
use pgmem_ir::{Expr, Leaf, Query, Statement};
use pgmem_storage::Txn;
use pgmem_types::context::with_search_path;
use pgmem_types::{SqlResult, Type};
use std::rc::Rc;
use std::sync::Arc;

/// A stored expression or query.
pub(crate) trait Stored: Clone {
    fn leaves(&mut self, f: &mut dyn FnMut(Leaf));
}

impl Stored for Expr {
    fn leaves(&mut self, f: &mut dyn FnMut(Leaf)) {
        self.walk_leaves_mut(f);
    }
}

impl Stored for Query {
    fn leaves(&mut self, f: &mut dyn FnMut(Leaf)) {
        self.walk_leaves_mut(f);
    }
}

impl Stored for Statement {
    fn leaves(&mut self, f: &mut dyn FnMut(Leaf)) {
        self.walk_leaves_mut(f);
    }
}

impl Stored for RuleBody {
    fn leaves(&mut self, f: &mut dyn FnMut(Leaf)) {
        self.condition.iter_mut().for_each(|e| e.walk_leaves_mut(f));
        self.actions.iter_mut().for_each(|a| a.walk_leaves_mut(f));
    }
}

pub(crate) trait Rewriter {
    /// Rewrites `stored`; `bind` binds it where it is used.
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>);

    /// Rewrites statement `s` of a SQL-standard function body, whose parameters have the types `params`;
    /// `bind` binds it as part of the body. A change that does not reach bodies leaves them alone.
    fn body(&self, _s: &mut Statement, _params: &[Type], _bind: impl Fn(&Binder, &Statement) -> SqlResult<()>) {}

    /// Rewrites `stored`, whose value is converted to `ty` without a cast (a default).
    fn value(&self, _stored: &mut Expr, _ty: &Type) {}
}

/// An object some of whose expressions a [`Rewriter`] changed: as it was and as it is now.
pub(crate) enum Change {
    Table(Arc<TableDef>, TableDef),
    /// The partition key of a table.
    PartitionKey(Arc<TableDef>, PartitionKey),
    View(Arc<ViewDef>, ViewDef),
    Type(Arc<TypeDef>, TypeDef),
    Function(FunctionDef),
    Policy(PolicyDef),
    Rule(RuleDef),
    Statistics(StatisticsDef),
    Trigger(TriggerDef),
}

impl Change {
    /// Whether this is a view, materialized view or rule that is in `other` as it was in `catalog`, the
    /// one the change was made for.
    pub(crate) fn is_query_unchanged_in(&self, catalog: &Catalog, other: &Catalog) -> bool {
        match self {
            Change::Table(old, _) => old.matview.is_some() && other.table_by_oid(old.oid) == Some(old),
            Change::View(old, _) => other.views().any(|v| v == old),
            Change::Rule(r) => other.rule_by_oid(r.oid) == catalog.rule_by_oid(r.oid),
            _ => false,
        }
    }
}

struct Visitor<'a, R> {
    rewriter: &'a R,
}

impl<R: Rewriter> Visitor<'_, R> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        self.rewriter.apply(stored, bind);
    }

    /// An expression over the columns of `table`, converted to `target` when that is given.
    fn over_table(&self, e: &mut Expr, table: &TableDef, target: Option<(&Type, i32)>) {
        self.over_scope(e, physical_scope(table, &table.name), target);
    }

    fn over_scope(&self, e: &mut Expr, scope: Scope, target: Option<(&Type, i32)>) {
        if let Some((ty, _)) = target {
            self.rewriter.value(e, ty);
        }
        let level = Level::new(scope);
        self.apply(e, |b, e| {
            let (bound, t) = b.bind_expr(e, &Ctx::new(&level).with_clause(Clause::Check))?;
            if let Some((ty, typmod)) = target {
                bind::coerce_assignment(b, bound, &t, ty, typmod, "")?;
            }
            Ok(())
        });
    }

    fn query(&self, q: &mut Query, search_path: &[String]) {
        let top = Level::new(Scope::default());
        self.apply(q, |b, q| with_search_path(search_path, || b.bind_query(q, &Ctx::new(&top)).map(|_| ())));
    }

    fn table(&self, table: &TableDef) -> TableDef {
        let mut def = table.clone();
        for c in def.columns.iter_mut().filter(|c| !c.dropped) {
            let target = Some((&c.ty, c.typmod));
            for e in c.default.iter_mut().chain(&mut c.own_default) {
                self.over_scope(e, Scope::default(), target);
            }
            if let Some(e) = &mut c.generated {
                self.over_table(e, table, target);
            }
        }
        for con in &mut def.constraints {
            match &mut con.kind {
                ConstraintKind::Check { expr } => self.over_table(expr, table, None),
                ConstraintKind::Exclude { elements, predicate, .. } => {
                    elements.iter_mut().map(|(e, _)| e).chain(predicate).for_each(|e| self.over_table(e, table, None));
                }
                _ => {}
            }
        }
        for i in &mut def.indexes {
            i.exprs.iter_mut().chain(&mut i.predicate).for_each(|e| self.over_table(e, table, None));
        }
        if let Some(mv) = &mut def.matview {
            let path = mv.search_path.clone();
            self.query(&mut mv.query, &path);
        }
        def
    }

    fn function(&self, f: &FunctionDef) -> FunctionDef {
        let mut def = f.clone();
        for a in &mut def.args {
            if let Some(e) = &mut a.default {
                self.over_scope(e, Scope::default(), Some((&a.ty, -1)));
            }
        }
        if let Some(body) = &mut def.sql_body {
            let (arguments, types) = crate::functions::standard_arguments(f);
            let mut new = SqlBody::clone(body);
            for s in &mut new.statements {
                bind::in_body(Some(Rc::clone(&arguments)), || {
                    self.rewriter.body(s, &types, |b, s| {
                        with_search_path(&body.search_path, || crate::functions::bind_statement(b, s, bind::Purpose::Read))
                    });
                });
            }
            if new != **body {
                *body = Arc::new(new);
            }
        }
        def
    }
}

/// What `rewriter` makes of the expressions of `table`.
pub(crate) fn rewrite_table<R: Rewriter>(table: &TableDef, rewriter: &R) -> TableDef {
    Visitor { rewriter }.table(table)
}

/// What `rewriter` makes of `expr`, an expression over the columns of `table`.
pub(crate) fn rewrite_over_table<R: Rewriter>(expr: &Expr, table: &TableDef, rewriter: &R) -> Expr {
    let mut expr = expr.clone();
    Visitor { rewriter }.over_table(&mut expr, table, None);
    expr
}

/// What `rewriter` makes of the expressions `catalog` stores.
pub(crate) fn changes<R: Rewriter>(catalog: &Catalog, rewriter: &R) -> Vec<Change> {
    changes_of(catalog, catalog, rewriter)
}

/// What `rewriter` makes of the expressions of `defs`, some of the definitions of `catalog`.
pub(crate) fn changes_of<R: Rewriter>(defs: &Catalog, catalog: &Catalog, rewriter: &R) -> Vec<Change> {
    let r = Visitor { rewriter };
    let mut out = Vec::new();
    for t in defs.tables() {
        let def = r.table(t);
        if def != **t {
            out.push(Change::Table(Arc::clone(t), def));
        }
        if let Some(old) = catalog.partition_key(t.oid) {
            let mut key = old.clone();
            for part in &mut key.parts {
                if let PartitionKeyPart::Expr(e) = part {
                    r.over_table(e, t, None);
                }
            }
            if key != *old {
                out.push(Change::PartitionKey(Arc::clone(t), key));
            }
        }
    }
    for v in defs.views() {
        let mut def = (**v).clone();
        r.query(&mut def.query, &v.search_path);
        if def != **v {
            out.push(Change::View(Arc::clone(v), def));
        }
    }
    for t in defs.types() {
        let mut def = (**t).clone();
        if let TypeDefKind::Domain { base, typmod, default, checks, .. } = &mut def.kind {
            if let Some(e) = default {
                r.over_scope(e, Scope::default(), Some((base, *typmod)));
            }
            for c in checks {
                r.apply(&mut c.expr, |b, e| b.bind_domain_check(e, base).map(|_| ()));
            }
        }
        if def != **t {
            out.push(Change::Type(Arc::clone(t), def));
        }
    }
    for f in defs.functions() {
        let def = r.function(f);
        if def != **f {
            out.push(Change::Function(def));
        }
    }
    for p in defs.policies() {
        let Some(table) = catalog.table_by_oid(p.table) else { continue };
        let mut def = (**p).clone();
        let level = Level::new(physical_scope(table, &table.name));
        for x in def.exprs_mut() {
            let stored = x.clone();
            r.apply(&mut x.expr, |b, e| {
                let ctx = Ctx::new(&level).with_clause(Clause::Policy);
                stored.in_context(|| b.bind_predicate(e, "POLICY", &ctx)).map(|_| ())
            });
        }
        if def != **p {
            out.push(Change::Policy(def));
        }
    }
    for rule in defs.rules() {
        let Some(table) = crate::rules::event_table(catalog, rule.table) else { continue };
        let mut body = crate::rules::body(rule);
        rule.in_context(|| crate::rules::assigned_values(catalog, &mut body.actions, &mut |e, ty| rewriter.value(e, ty)));
        let keys = crate::rules::action_keys(&mut body.actions);
        r.apply(&mut body, |b, body| rule.in_context(|| crate::rules::bind_body_noting(b, &table, body, &keys)));
        let def = RuleDef { condition: body.condition, actions: body.actions, ..(**rule).clone() };
        if def != **rule {
            out.push(Change::Rule(def));
        }
    }
    for s in defs.statistics() {
        let Some(table) = catalog.table_by_oid(s.table) else { continue };
        let mut def = (**s).clone();
        def.exprs.iter_mut().for_each(|e| r.over_table(e, table, None));
        if def != **s {
            out.push(Change::Statistics(def));
        }
    }
    for t in defs.triggers() {
        let Some(table) = catalog.table_by_oid(t.table) else { continue };
        let mut def = (**t).clone();
        if let Some(e) = &mut def.when {
            let mut scope = physical_scope(table, "new");
            scope.cols.extend(physical_scope(table, "old").cols);
            r.over_scope(e, scope, None);
        }
        if def != **t {
            out.push(Change::Trigger(def));
        }
    }
    out
}

/// Puts the changed objects in the catalog.
pub(crate) fn store(txn: &mut Txn, changes: Vec<Change>) {
    store_in(txn.catalog_mut(), changes);
}

pub(crate) fn store_in(catalog: &mut Catalog, changes: Vec<Change>) {
    for change in changes {
        match change {
            Change::Table(old, new) => catalog.replace_table(&old.qualified(), new),
            Change::PartitionKey(table, key) => catalog.set_partition_key(table.oid, Some(key)),
            Change::View(old, new) => catalog.replace_view(&QualName::new(&old.schema, &old.name), new),
            Change::Type(old, new) => catalog.replace_type(&QualName::new(&old.schema, &old.name), new),
            Change::Function(def) => catalog.put_function(def),
            Change::Policy(def) => catalog.put_policy(def),
            Change::Rule(def) => catalog.put_rule(def),
            Change::Statistics(def) => catalog.put_statistics(def),
            Change::Trigger(def) => catalog.put_trigger(def),
        }
    }
}
