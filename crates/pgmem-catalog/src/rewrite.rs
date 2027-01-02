//! Names in stored expressions. Postgres stores expressions resolved to OIDs, so renames and schema
//! moves do not invalidate them. pgmem keeps unbound IR with names, canonicalized to
//! schema-qualified ones when stored, so a rename rewrites them in every definition.

use super::{Catalog, ColumnDef, Constraint, ConstraintKind, FunctionDef, IndexDef, PartitionKeyPart, PolicyDef, QualName, RuleDef};
use super::{StatisticsDef, TableDef, TriggerDef, TypeDef, TypeDefKind, ViewDef};
use pgmem_ir::{Expr, Leaf, ObjectName, Query};
use pgmem_types::context::Pins;
use std::sync::Arc;

/// An old name and the new one.
pub type Renamed = (QualName, QualName);

impl Catalog {
    /// Type names, and the default names (`_name`) of their array types, each replaced at most once.
    pub fn rewrite_type_refs(&mut self, renamed: &[Renamed]) {
        // A type of its own that has the default name of the array type, which then has another.
        let others: Vec<QualName> = renamed
            .iter()
            .map(|(old, _)| QualName::new(&old.schema, &format!("_{}", old.name)))
            .filter(|n| self.has_type_named(n) && !renamed.iter().any(|(_, new)| new == n))
            .collect();
        self.rewrite_names(&mut |leaf| {
            let Leaf::Type(ty) = leaf else { return };
            let Some(schema) = ty.schema.as_deref() else { return };
            let of = |name: &str| renamed.iter().find(|(old, _)| old.schema == schema && old.name == name).map(|(_, new)| new);
            let is_other = |name: &str| others.iter().any(|o| o.schema == schema && o.name == name);
            let (new, name) = if let Some(new) = of(&ty.name) {
                (new, new.name.clone())
            } else if let Some(new) = ty.name.strip_prefix('_').filter(|_| !is_other(&ty.name)).and_then(of) {
                (new, format!("_{}", new.name))
            } else {
                return;
            };
            ty.schema = Some(new.schema.clone());
            ty.name = name;
        });
    }

    /// Whether a type or relation, not an array type, has this name.
    pub(crate) fn has_type_named(&self, name: &QualName) -> bool {
        self.types.contains_key(name) || self.tables.contains_key(name) || self.views.contains_key(name)
    }

    /// Collations named by `COLLATE`.
    pub fn rewrite_collation_refs(&mut self, renamed: &[Renamed]) {
        self.rewrite_names(&mut |leaf| {
            if let Leaf::Collation(name, _) = leaf
                && let Some((_, new)) = renamed.iter().find(|(old, _)| name.schema() == Some(&old.schema) && name.base() == old.name)
            {
                *name = ObjectName(vec![new.schema.clone(), new.name.clone()]);
            }
        });
    }

    /// `ALTER SCHEMA old RENAME TO new`: the schema of every qualified type, collation, relation and
    /// function name, and the stored search paths.
    pub fn rewrite_schema_refs(&mut self, old: &str, new: &str) {
        self.rewrite_names(&mut |leaf| match leaf {
            Leaf::Type(ty) if ty.schema.as_deref() == Some(old) => ty.schema = Some(new.to_owned()),
            Leaf::Collation(name, _) | Leaf::Relation(name) | Leaf::Target(name) | Leaf::Function(name, ..)
                if name.schema() == Some(old) =>
            {
                new.clone_into(&mut name.0[0]);
            }
            _ => {}
        });
        let replace = |path: &mut Vec<String>| -> bool {
            let mut changed = false;
            for s in path.iter_mut().filter(|s| *s == old) {
                new.clone_into(s);
                changed = true;
            }
            changed
        };
        let snapshot = self.clone();
        for t in snapshot.tables() {
            let mut def = (**t).clone();
            if def.matview.as_mut().is_some_and(|mv| replace(&mut mv.context.search_path)) {
                let key = def.qualified();
                self.replace_table(&key, def);
            }
        }
        for v in snapshot.views() {
            let mut def = (**v).clone();
            if replace(&mut def.context.search_path) {
                self.replace_view(&QualName::new(&def.schema, &def.name), def);
            }
        }
        for f in snapshot.functions() {
            let mut def = (**f).clone();
            if def.sql_body.as_mut().is_some_and(|b| replace(&mut Arc::make_mut(b).search_path)) {
                self.put_function(def);
            }
        }
        let pinned = |pins: &mut Arc<Pins>| {
            let names = |pins: &Pins| pins.relations.iter().chain(&pins.functions).any(|(n, _)| n.len() > 1 && n[0] == old);
            if names(pins) {
                let pins = Arc::make_mut(pins);
                for (name, _) in pins.relations.iter_mut().chain(&mut pins.functions).filter(|(n, _)| n.len() > 1 && n[0] == old) {
                    new.clone_into(&mut name[0]);
                }
            }
        };
        for p in snapshot.policies() {
            let mut def = (**p).clone();
            for e in def.exprs_mut() {
                replace(&mut e.search_path);
                pinned(&mut e.pins);
            }
            if def != **p {
                self.put_policy(def);
            }
        }
        for r in snapshot.rules() {
            let mut def = (**r).clone();
            replace(&mut def.search_path);
            pinned(&mut def.pins);
            if def != **r {
                self.put_rule(def);
            }
        }
    }

    /// Visits the names in every stored expression, and stores the definitions `f` changed.
    pub fn rewrite_names(&mut self, f: &mut dyn FnMut(Leaf)) {
        let snapshot = self.clone();
        for t in snapshot.tables() {
            rewrite_table_names(self, t, &snapshot, f);
        }
        for v in snapshot.views() {
            rewrite_view_names(self, v, f);
        }
        for t in snapshot.types() {
            rewrite_type_def_names(self, t, f);
        }
        for func in snapshot.functions() {
            rewrite_function_names(self, func, f);
        }
        for p in snapshot.policies() {
            rewrite_policy_names(self, p, f);
        }
        for s in snapshot.statistics() {
            rewrite_statistics_names(self, s, f);
        }
        for r in snapshot.rules() {
            rewrite_rule_names(self, r, f);
        }
        for tr in snapshot.triggers() {
            rewrite_trigger_names(self, tr, f);
        }
    }
}

fn visit_expr_names(e: &mut Expr, f: &mut dyn FnMut(Leaf)) {
    e.walk_leaves_mut(f);
}

fn visit_query_names(q: &mut Query, f: &mut dyn FnMut(Leaf)) {
    q.walk_leaves_mut(f);
}

fn rewrite_column_names(col: &mut ColumnDef, f: &mut dyn FnMut(Leaf)) {
    for e in col.default.iter_mut().chain(&mut col.own_default) {
        visit_expr_names(e, f);
    }
    if let Some(e) = &mut col.generated {
        visit_expr_names(e, f);
    }
}

fn rewrite_table_constraint_names(con: &mut Constraint, f: &mut dyn FnMut(Leaf)) {
    match &mut con.kind {
        ConstraintKind::Check { expr } => visit_expr_names(expr, f),
        ConstraintKind::Exclude { elements, predicate, .. } => {
            for (e, _) in elements {
                visit_expr_names(e, f);
            }
            if let Some(p) = predicate {
                visit_expr_names(p, f);
            }
        }
        _ => {}
    }
}

fn rewrite_index_names(idx: &mut IndexDef, f: &mut dyn FnMut(Leaf)) {
    for e in &mut idx.exprs {
        visit_expr_names(e, f);
    }
    if let Some(p) = &mut idx.predicate {
        visit_expr_names(p, f);
    }
}

fn rewrite_table_names(cat: &mut Catalog, table: &TableDef, snapshot: &Catalog, f: &mut dyn FnMut(Leaf)) {
    let mut def = table.clone();
    for col in &mut def.columns {
        rewrite_column_names(col, f);
    }
    for con in &mut def.constraints {
        rewrite_table_constraint_names(con, f);
    }
    for idx in &mut def.indexes {
        rewrite_index_names(idx, f);
    }
    if let Some(mv) = &mut def.matview {
        visit_query_names(&mut mv.query, f);
    }
    if def != *table {
        let key = def.qualified();
        cat.replace_table(&key, def);
    }
    if let Some(pk) = snapshot.partition_key(table.oid) {
        let mut key = pk.clone();
        for part in &mut key.parts {
            if let PartitionKeyPart::Expr(e) = part {
                visit_expr_names(e, f);
            }
        }
        if key != *pk {
            cat.set_partition_key(table.oid, Some(key));
        }
    }
}

fn rewrite_view_names(cat: &mut Catalog, view: &ViewDef, f: &mut dyn FnMut(Leaf)) {
    let mut def = view.clone();
    visit_query_names(&mut def.query, f);
    if def != *view {
        cat.replace_view(&QualName::new(&def.schema, &def.name), def);
    }
}

fn rewrite_type_def_names(cat: &mut Catalog, original: &TypeDef, f: &mut dyn FnMut(Leaf)) {
    let mut def = original.clone();
    if let TypeDefKind::Domain { default, checks, .. } = &mut def.kind {
        if let Some(e) = default {
            visit_expr_names(e, f);
        }
        for c in checks {
            visit_expr_names(&mut c.expr, f);
        }
    }
    if def != *original {
        cat.replace_type(&QualName::new(&def.schema, &def.name), def);
    }
}

fn rewrite_function_names(cat: &mut Catalog, func: &FunctionDef, f: &mut dyn FnMut(Leaf)) {
    let mut def = func.clone();
    for arg in &mut def.args {
        if let Some(e) = &mut arg.default {
            visit_expr_names(e, f);
        }
    }
    if let Some(body) = &mut def.sql_body {
        Arc::make_mut(body).statements.iter_mut().for_each(|s| s.walk_leaves_mut(f));
    }
    if def != *func {
        cat.put_function(def);
    }
}

fn rewrite_policy_names(cat: &mut Catalog, policy: &PolicyDef, f: &mut dyn FnMut(Leaf)) {
    let mut def = policy.clone();
    for e in def.exprs_mut() {
        visit_expr_names(&mut e.expr, f);
    }
    if def != *policy {
        cat.put_policy(def);
    }
}

fn rewrite_rule_names(cat: &mut Catalog, rule: &RuleDef, f: &mut dyn FnMut(Leaf)) {
    let mut def = rule.clone();
    def.condition.iter_mut().for_each(|e| visit_expr_names(e, f));
    def.actions.iter_mut().for_each(|a| a.walk_leaves_mut(f));
    if def != *rule {
        cat.put_rule(def);
    }
}

fn rewrite_statistics_names(cat: &mut Catalog, stats: &StatisticsDef, f: &mut dyn FnMut(Leaf)) {
    let mut def = stats.clone();
    for e in &mut def.exprs {
        visit_expr_names(e, f);
    }
    if def != *stats {
        cat.put_statistics(def);
    }
}

fn rewrite_trigger_names(cat: &mut Catalog, trigger: &TriggerDef, f: &mut dyn FnMut(Leaf)) {
    let mut def = trigger.clone();
    if let Some(w) = &mut def.when {
        visit_expr_names(w, f);
    }
    if def != *trigger {
        cat.put_trigger(def);
    }
}
