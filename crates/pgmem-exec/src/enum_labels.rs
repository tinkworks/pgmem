//! `ALTER TYPE ... RENAME VALUE` in stored expressions. Postgres stores an enum constant as
//! its label's OID, so a renamed label shows up everywhere at once. Row values and partition
//! bounds do so here too, but a stored expression (a default, a CHECK, a view) keeps the
//! constant's text, which this module rewrites.
//!
//! The text alone does not say whether `'teal'` is the enum's label or just a string, so each
//! expression that contains the label is bound once more with its string constants numbered
//! ([`ConstantTypes`]), and only the ones the binder reads as a type holding the label change.
//!
//! A view's `reg*` constants are found the same way when it is created ([`store_reg_constants`]).

use crate::bind::dml::physical_scope;
use crate::bind::{self, Binder, Clause, Ctx, Level, Purpose, Scope};
use crate::plan::{self, Rel};
use crate::policy_refs::RuleBody;
use pgmem_catalog::{Catalog, ConstraintKind, FIRST_USER_OID, Oid, PartitionKeyPart, QualName, TableDef, TypeDefKind};
use pgmem_ir::{Expr, Leaf, Query, Statement};
use pgmem_storage::Txn;
use pgmem_types::context::{self, with_search_path};
use pgmem_types::usertype::{EnumLabel, Registry};
use pgmem_types::{RegKind, SqlError, SqlResult, Type, Value, text};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// While an expression with numbered string constants binds: each stand-in text with the
/// constant it stands for, and the types those constants were read as.
#[derive(Default)]
pub(crate) struct ConstantTypes {
    originals: HashMap<String, (usize, String)>,
    read_as: RefCell<Vec<(usize, Type)>>,
}

impl ConstantTypes {
    /// The constant `text` stands for, noting that it is read as `ty`; `text` itself when it
    /// is no stand-in.
    pub(crate) fn read<'a>(&'a self, text: &'a str, ty: &Type) -> &'a str {
        let Some((n, original)) = self.originals.get(text) else { return text };
        self.read_as.borrow_mut().push((*n, ty.clone()));
        original
    }
}

impl Binder<'_> {
    /// Notes the string constants that make up column `n` of `rel`, the operand of a UNION,
    /// as read as `ty`.
    pub(crate) fn note_column_constants(&self, rel: &Rel, n: usize, ty: &Type) {
        let Some(types) = &self.constant_types else { return };
        let note = |row: &[plan::Expr]| {
            if let Some(plan::Expr::Const(Value::Text(s))) = row.get(n) {
                types.read(s, ty);
            }
        };
        match rel {
            Rel::Project { exprs, .. } => note(exprs),
            Rel::Values { rows } => rows.iter().for_each(|r| note(r)),
            Rel::Sort { input, .. } | Rel::Limit { input, .. } | Rel::Distinct { input, .. } => self.note_column_constants(input, n, ty),
            Rel::SetOp { left, right, .. } => {
                self.note_column_constants(left, n, ty);
                self.note_column_constants(right, n, ty);
            }
            _ => {}
        }
    }
}

type Visit<'v> = &'v mut dyn FnMut(&mut String);

/// A stored expression or query.
pub(crate) trait Stored: Clone {
    fn strings(&mut self, f: Visit);
}

impl Stored for Expr {
    fn strings(&mut self, f: Visit) {
        self.walk_leaves_mut(&mut |leaf| {
            if let Leaf::String(s) = leaf {
                f(s);
            }
        });
    }
}

impl Stored for Query {
    fn strings(&mut self, f: Visit) {
        self.walk_leaves_mut(&mut |leaf| {
            if let Leaf::String(s) = leaf {
                f(s);
            }
        });
    }
}

impl Stored for Statement {
    fn strings(&mut self, f: Visit) {
        self.walk_leaves_mut(&mut |leaf| {
            if let Leaf::String(s) = leaf {
                f(s);
            }
        });
    }
}

impl Stored for RuleBody {
    fn strings(&mut self, f: Visit) {
        self.condition.iter_mut().for_each(|e| e.strings(f));
        self.actions.iter_mut().for_each(|a| a.strings(f));
    }
}

/// Replaces the string constants of `stored` that are `wanted` with what `new_text` makes of
/// them and the types the binder reads them as; `bind` binds `stored`, whose parameters have the
/// types `params`, where it is used. False if that fails.
fn rewrite_constants<S: Stored>(
    catalog: &Catalog,
    stored: &mut S,
    params: &[Type],
    wanted: impl Fn(&str) -> bool,
    bind: impl Fn(&Binder, &S) -> SqlResult<()>,
    mut new_text: impl FnMut(&str, &[&Type]) -> Option<String>,
) -> bool {
    let mut holds = false;
    stored.strings(&mut |s| holds = holds || wanted(s));
    if !holds {
        return true;
    }
    // Constants are told apart by their place. An expression that has to equal another
    // one (GROUP BY and the select list) binds only when equal constants stay equal: then
    // they are told apart by their text.
    for by_place in [true, false] {
        let mut types = ConstantTypes::default();
        let mut numbered = stored.clone();
        let mut n = 0;
        let mut texts: Vec<String> = Vec::new();
        numbered.strings(&mut |s| {
            if wanted(s) {
                let id = if by_place { None } else { texts.iter().position(|t| t == s) }.unwrap_or(texts.len());
                if id == texts.len() {
                    texts.push(s.clone());
                }
                let stand_in = format!("\u{1}{id}\u{1}");
                types.originals.insert(stand_in.clone(), (id, std::mem::replace(s, stand_in)));
            }
        });
        let mut b = Binder::new(catalog, params);
        b.constant_types = Some(types);
        if b.quietly(|| b.deferring_conversions(|| bind(&b, &numbered))).is_err() {
            continue;
        }
        let read_as = b.constant_types.take().map(|t| t.read_as.into_inner()).unwrap_or_default();
        stored.strings(&mut |s| {
            if wanted(s) {
                let id = if by_place { n } else { texts.iter().position(|t| t == s).unwrap_or(usize::MAX) };
                n += 1;
                let types: Vec<&Type> = read_as.iter().filter(|(i, _)| *i == id).map(|(_, ty)| ty).collect();
                if let Some(new) = new_text(s, &types) {
                    *s = new;
                }
            }
        });
        return true;
    }
    false
}

/// The labels enum types have in both catalogs, for another value each: one was renamed, and
/// another value got its name.
pub(crate) fn reused_labels(before: &Catalog, now: &Catalog) -> Vec<String> {
    let mut reused = Vec::new();
    for t in before.types() {
        let (TypeDefKind::Enum { labels: had }, Some(TypeDefKind::Enum { labels })) = (&t.kind, now.type_by_oid(t.oid).map(|t| &t.kind))
        else {
            continue;
        };
        let other = |l: &&EnumLabel| labels.iter().any(|n| n.label == l.label && n.oid != l.oid);
        reused.extend(had.iter().filter(other).map(|l| l.label.clone()));
    }
    reused
}

/// Whether the constants of `stored` that hold one of `labels` are the same values with the types
/// `others`. `bind` binds it where it is used, as for [`rewrite_constants`].
pub(crate) fn constants_stay<S: Stored>(
    catalog: &Catalog,
    stored: &S,
    params: &[Type],
    labels: &[String],
    others: &Arc<Registry>,
    bind: impl Fn(&Binder, &S) -> SqlResult<()>,
) -> bool {
    let other = context::Context { types: Arc::clone(others), ..context::current() };
    let stays = |s: &str, ty: &Type| {
        if !holds_labels(ty) {
            return true;
        }
        let before = text::decode(s, ty).ok();
        let _guard = context::enter(other.clone());
        before == text::decode(s, ty).ok()
    };
    let mut all_stay = true;
    let holds_one = |s: &str| labels.iter().any(|l| s.contains(l.as_str()));
    let bound = rewrite_constants(catalog, &mut stored.clone(), params, holds_one, bind, |s, types| {
        all_stay &= types.iter().all(|ty| stays(s, ty));
        None
    });
    bound && all_stay
}

/// Whether the text of a value of `ty` can hold enum labels.
fn holds_labels(ty: &Type) -> bool {
    matches!(ty, Type::Enum(_) | Type::Array(_) | Type::Composite(_) | Type::Range(_) | Type::Multirange(_))
}

/// Replaces the `reg*` constants of a view's query, written under the current search path, with
/// the OIDs they name, and returns the user objects among them. Postgres stores OIDs: the view
/// keeps meaning the same objects when the search path changes or they are renamed.
pub(crate) fn store_reg_constants(catalog: &Catalog, q: &mut Query) -> SqlResult<Vec<Oid>> {
    let top = Level::new(Scope::default());
    store_constants(catalog, q, &[], |b: &Binder, q: &Query| b.bind_query(q, &Ctx::new(&top)).map(|_| ()))
}

/// [`store_reg_constants`] for a statement of a function body with these parameters.
pub(crate) fn store_body_constants(catalog: &Catalog, s: &mut Statement, params: &[Type]) -> SqlResult<()> {
    store_constants(catalog, s, params, |b: &Binder, s: &Statement| crate::functions::bind_statement(b, s, Purpose::Read)).map(drop)
}

/// [`store_reg_constants`] for a rule on `table`.
pub(crate) fn store_rule_constants(catalog: &Catalog, table: &TableDef, body: &mut RuleBody) -> SqlResult<Vec<Oid>> {
    store_constants(catalog, body, &[], |b: &Binder, body: &RuleBody| crate::rules::bind_body(b, table, body))
}

fn store_constants<S: Stored>(
    catalog: &Catalog,
    stored: &mut S,
    params: &[Type],
    bind: impl Fn(&Binder, &S) -> SqlResult<()>,
) -> SqlResult<Vec<Oid>> {
    let user = context::search_path().user;
    let mut constants: Vec<Oid> = Vec::new();
    let mut refused = false;
    rewrite_constants(
        catalog,
        stored,
        params,
        |s| crate::reg::names_object(s, catalog, &user),
        bind,
        |s, types| {
            let (first, rest) = types.split_first()?;
            if rest.iter().any(|t| t != first) {
                return None;
            }
            let oids = crate::reg::const_oids(first, s, catalog, &user)?;
            refused |= **first == Type::Reg(RegKind::Role);
            let number = |c: char| !c.is_ascii_digit();
            for oid in oids.split(number).filter_map(|n| n.parse().ok()).filter(|o| *o >= FIRST_USER_OID) {
                if !constants.contains(&oid) {
                    constants.push(oid);
                }
            }
            Some(oids)
        },
    );
    if refused {
        return Err(SqlError::feature_not_supported("constant of the type regrole cannot be used here"));
    }
    Ok(constants)
}

struct Rename<'a> {
    /// The catalog before the rename.
    catalog: &'a Catalog,
    enum_type: Type,
    from: &'a str,
    to: &'a str,
    /// The session's context with the type as it is after the rename.
    renamed: context::Context,
}

impl Rename<'_> {
    /// Rewrites the constants of `stored` that hold the label; `bind` binds it where it is
    /// used.
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let new_text = |s: &str, types: &[&Type]| types.iter().find_map(|ty| self.renamed_text(s, ty));
        rewrite_constants(self.catalog, stored, &[], |s| s.contains(self.from), bind, new_text);
    }

    /// The text of constant `s` of type `ty` after the rename, when that changes it.
    fn renamed_text(&self, s: &str, ty: &Type) -> Option<String> {
        if *ty == self.enum_type {
            return (s == self.from).then(|| self.to.to_owned());
        }
        // An array, composite or range of the enum: what its value prints as before and after.
        if !holds_labels(ty) {
            return None;
        }
        let value = text::decode(s, ty).ok()?;
        let before = text::encode(&value, ty).ok()?;
        let after = {
            let _guard = context::enter(self.renamed.clone());
            text::encode(&value, ty).ok()?
        };
        (before != after).then_some(after)
    }

    /// An expression over the columns of `table`, converted to `target` when that is given.
    fn over_table(&self, e: &mut Expr, table: &TableDef, target: Option<(&Type, i32)>) {
        self.over_scope(e, physical_scope(table, &table.name), target);
    }

    fn over_scope(&self, e: &mut Expr, scope: Scope, target: Option<(&Type, i32)>) {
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
            if let Some(e) = &mut c.default {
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
}

/// Renames label `from` of the enum `oid` to `to` in the constants of every stored expression.
/// `renamed` is the registry of types after the rename, which the catalog does not have yet.
pub(crate) fn rename_in_expressions(txn: &mut Txn, oid: Oid, from: &str, to: &str, renamed: Arc<Registry>) {
    let catalog = txn.catalog().clone();
    let r = Rename {
        catalog: &catalog,
        enum_type: Type::Enum(oid),
        from,
        to,
        renamed: context::Context { types: renamed, ..context::current() },
    };
    for t in catalog.tables() {
        let def = r.table(t);
        if def != **t {
            txn.catalog_mut().replace_table(&t.qualified(), def);
        }
        if let Some(old) = catalog.partition_key(t.oid) {
            let mut key = old.clone();
            for part in &mut key.parts {
                if let PartitionKeyPart::Expr(e) = part {
                    r.over_table(e, t, None);
                }
            }
            if key != *old {
                txn.catalog_mut().set_partition_key(t.oid, Some(key));
            }
        }
    }
    for v in catalog.views() {
        let mut def = (**v).clone();
        r.query(&mut def.query, &v.search_path);
        if def != **v {
            txn.catalog_mut().replace_view(&QualName::new(&v.schema, &v.name), def);
        }
    }
    for t in catalog.types() {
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
            txn.catalog_mut().replace_type(&QualName::new(&t.schema, &t.name), def);
        }
    }
    for f in catalog.functions() {
        let mut def = (**f).clone();
        for a in &mut def.args {
            if let Some(e) = &mut a.default {
                r.over_scope(e, Scope::default(), Some((&a.ty, -1)));
            }
        }
        if def != **f {
            txn.catalog_mut().put_function(def);
        }
    }
    for p in catalog.policies() {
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
            txn.catalog_mut().put_policy(def);
        }
    }
    let mut updated = catalog.clone();
    for rule in catalog.rules() {
        crate::rules::update(
            &mut updated,
            |r| r.oid == rule.oid,
            |_, table, body, _| {
                r.apply(body, |b, body| rule.in_context(|| crate::rules::bind_body(b, table, body)));
            },
        );
    }
    for rule in updated.rules() {
        if catalog.rule_by_oid(rule.oid) != Some(rule) {
            txn.catalog_mut().put_rule((**rule).clone());
        }
    }
    for s in catalog.statistics() {
        let Some(table) = catalog.table_by_oid(s.table) else { continue };
        let mut def = (**s).clone();
        def.exprs.iter_mut().for_each(|e| r.over_table(e, table, None));
        if def != **s {
            txn.catalog_mut().put_statistics(def);
        }
    }
    for t in catalog.triggers() {
        let Some(table) = catalog.table_by_oid(t.table) else { continue };
        let mut def = (**t).clone();
        if let Some(e) = &mut def.when {
            let mut scope = physical_scope(table, "new");
            scope.cols.extend(physical_scope(table, "old").cols);
            r.over_scope(e, scope, None);
        }
        if def != **t {
            txn.catalog_mut().put_trigger(def);
        }
    }
}
