//! The definitions that name a schema or collation by its OID, in a `regnamespace` or `regcollation` constant
//! or a `COLLATE`: a quick look before the dependency graph is worked out, and what `CASCADE` locks. The quick
//! look also finds what may name a relation.

use crate::catalog_views::{rule_objects, trigger_when_relations, trigger_when_users};
use pgmem_catalog::{Catalog, ConstraintKind, FunctionDef, Oid, PartitionKeyPart, TableDef, TriggerDef, TypeDefKind};
use pgmem_ir::{Expr, Leaf, Literal, Query};

/// What names one of the objects.
#[derive(Default)]
pub(crate) struct ConstantUsers {
    /// Tables and views, also for what belongs to one (a policy, trigger or rule).
    pub relations: Vec<Oid>,
    /// Domains whose default does, which goes with the domain.
    pub domains: Vec<Oid>,
    pub functions: Vec<Oid>,
    /// Whether a CHECK constraint of a domain does, which goes alone.
    pub in_domain_check: bool,
}

impl ConstantUsers {
    pub(crate) fn of(catalog: &Catalog, objects: &[Oid]) -> ConstantUsers {
        if objects.is_empty() {
            return ConstantUsers::default();
        }
        Names { catalog, objects, relations: false }.find()
    }

    /// Those whose own expressions, queries and bodies may name one of `relations`, in `FROM` or in a constant.
    /// A number in a string counts as one. A relation's own columns and constraints do not count. Not looked at:
    /// what a policy reads in `FROM` and what a rule uses, which `policies_reading` and `rules_reading` know.
    pub(crate) fn of_relations(catalog: &Catalog, relations: &[Oid]) -> ConstantUsers {
        Names { catalog, objects: relations, relations: true }.find()
    }

    /// Whether the body or an argument default of `f` may name `relation`, as [`ConstantUsers::of_relations`] looks.
    pub(crate) fn may_name(catalog: &Catalog, f: &FunctionDef, relation: Oid) -> bool {
        Names { catalog, objects: &[relation], relations: true }.function(f)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.relations.is_empty() && self.domains.is_empty() && self.functions.is_empty() && !self.in_domain_check
    }
}

struct Names<'a> {
    catalog: &'a Catalog,
    objects: &'a [Oid],
    /// Whether the objects are relations.
    relations: bool,
}

impl Names<'_> {
    fn find(&self) -> ConstantUsers {
        let (names, catalog) = (self, self.catalog);
        let mut out = ConstantUsers::default();
        out.relations.extend(catalog.tables().filter(|t| names.table(t)).map(|t| t.oid));
        out.relations.extend(catalog.views().filter(|v| names.query(&v.query, &v.constants)).map(|v| v.oid));
        out.relations.extend(catalog.policies().filter(|p| p.exprs().any(|e| names.expr_with_queries(&e.expr))).map(|p| p.table));
        out.relations.extend(catalog.triggers().filter(|t| names.trigger(t)).map(|t| t.table));
        out.relations.extend(catalog.rules().filter(|r| names.any(&rule_objects(catalog, r))).map(|r| r.table));
        let of_statistics = catalog.statistics().filter(|s| s.exprs.iter().any(|e| names.expr(e)));
        out.relations.extend(of_statistics.map(|s| s.table));
        for t in catalog.types() {
            if let TypeDefKind::Domain { default, checks, .. } = &t.kind {
                out.domains.extend(default.as_ref().filter(|e| names.expr(e)).map(|_| t.oid));
                out.in_domain_check |= checks.iter().any(|c| names.expr(&c.expr));
            }
        }
        out.functions.extend(catalog.functions().filter(|f| names.function(f)).map(|f| f.oid));
        out
    }

    fn any(&self, oids: &[Oid]) -> bool {
        oids.iter().any(|o| self.objects.contains(o))
    }

    fn leaf(&self, leaf: &Leaf) -> bool {
        let oid = match leaf {
            Leaf::Relation(name) | Leaf::Target(name) if self.relations => name.relation_oid(),
            Leaf::String(s) if self.relations => s.parse().ok(),
            Leaf::String(s) => crate::reg::stored_oid(s),
            Leaf::Collation(name, _) => crate::collation::find(self.catalog, name).ok().flatten(),
            _ => None,
        };
        oid.is_some_and(|o| self.objects.contains(&o))
    }

    fn expr(&self, e: &Expr) -> bool {
        if self.relations {
            let mut found = false;
            // Without a copy. Of the expressions with subqueries, a policy's go to `expr_with_queries`, and
            // rules are not looked at.
            e.walk(&mut |x| {
                if let Expr::Literal(Literal::String(s)) | Expr::TypedString { value: s, .. } = x {
                    found |= s.parse().is_ok_and(|o| self.objects.contains(&o));
                }
            });
            return found;
        }
        self.expr_with_queries(e)
    }

    /// [`Names::expr`] of a policy's expression, which can have subqueries.
    fn expr_with_queries(&self, e: &Expr) -> bool {
        let mut found = false;
        e.clone().walk_leaves_mut(&mut |leaf| found |= self.leaf(&leaf));
        found
    }

    /// Whether the `WHEN` condition of `t` does. The columns it reads of the trigger's own table do not count.
    fn trigger(&self, t: &TriggerDef) -> bool {
        if t.when.is_none() {
            return false;
        }
        if self.relations {
            return trigger_when_relations(self.catalog, t).iter().any(|r| *r != t.table && self.objects.contains(r));
        }
        self.any(&trigger_when_users(self.catalog, t).1)
    }

    fn query(&self, q: &Query, constants: &[Oid]) -> bool {
        let mut found = self.any(constants);
        if !found {
            q.clone().walk_leaves_mut(&mut |leaf| found |= self.leaf(&leaf));
        }
        found
    }

    fn table(&self, t: &TableDef) -> bool {
        if self.relations && self.objects.contains(&t.oid) {
            return false;
        }
        if let Some(m) = &t.matview {
            return self.query(&m.query, &m.constants);
        }
        let columns = t.live_columns().flat_map(|(_, c)| c.generated.iter().chain(&c.default).chain(&c.own_default));
        let constraints = t.constraints.iter().flat_map(|c| match &c.kind {
            ConstraintKind::Check { expr } => vec![expr],
            ConstraintKind::Exclude { elements, predicate, .. } => elements.iter().map(|(e, _)| e).chain(predicate).collect(),
            _ => Vec::new(),
        });
        let indexes = t.indexes.iter().flat_map(|i| i.exprs.iter().chain(&i.predicate));
        let key = self.catalog.partition_key(t.oid).into_iter().flat_map(|k| &k.parts);
        let key = key.filter_map(|p| if let PartitionKeyPart::Expr(e) = p { Some(e) } else { None });
        columns.chain(constraints).chain(indexes).chain(key).any(|e| self.expr(e))
    }

    fn function(&self, f: &FunctionDef) -> bool {
        let mut found = f.args.iter().filter_map(|a| a.default.as_ref()).any(|e| self.expr(e));
        for mut statement in f.sql_body.iter().flat_map(|b| &b.statements).cloned() {
            statement.walk_leaves_mut(&mut |leaf| found |= self.leaf(&leaf));
        }
        found
    }
}
