//! The definitions that name a schema or collation by its OID, in a `regnamespace` or `regcollation` constant
//! or a `COLLATE`: a quick look before the dependency graph is worked out, and what `CASCADE` locks.

use crate::catalog_views::{rule_objects, trigger_when_users};
use pgmem_catalog::{Catalog, ConstraintKind, FunctionDef, Oid, PartitionKeyPart, TableDef, TypeDefKind};
use pgmem_ir::{Expr, Leaf, Query};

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
        let mut out = ConstantUsers::default();
        if objects.is_empty() {
            return out;
        }
        let names = Names { catalog, objects };
        out.relations.extend(catalog.tables().filter(|t| names.table(t)).map(|t| t.oid));
        out.relations.extend(catalog.views().filter(|v| names.query(&v.query, &v.constants)).map(|v| v.oid));
        out.relations.extend(catalog.policies().filter(|p| p.exprs().any(|e| names.expr(&e.expr))).map(|p| p.table));
        let of_trigger = |t: &pgmem_catalog::TriggerDef| t.when.is_some() && names.any(&trigger_when_users(catalog, t).1);
        out.relations.extend(catalog.triggers().filter(|t| of_trigger(t)).map(|t| t.table));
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

    pub(crate) fn is_empty(&self) -> bool {
        self.relations.is_empty() && self.domains.is_empty() && self.functions.is_empty() && !self.in_domain_check
    }
}

struct Names<'a> {
    catalog: &'a Catalog,
    objects: &'a [Oid],
}

impl Names<'_> {
    fn any(&self, oids: &[Oid]) -> bool {
        oids.iter().any(|o| self.objects.contains(o))
    }

    fn leaf(&self, leaf: &Leaf) -> bool {
        let oid = match leaf {
            Leaf::String(s) => crate::reg::stored_oid(s),
            Leaf::Collation(name) => crate::collation::find(self.catalog, name).ok().flatten(),
            _ => None,
        };
        oid.is_some_and(|o| self.objects.contains(&o))
    }

    fn expr(&self, e: &Expr) -> bool {
        let mut found = false;
        e.clone().walk_leaves_mut(&mut |leaf| found |= self.leaf(&leaf));
        found
    }

    fn query(&self, q: &Query, constants: &[Oid]) -> bool {
        let mut found = self.any(constants);
        if !found {
            q.clone().walk_leaves_mut(&mut |leaf| found |= self.leaf(&leaf));
        }
        found
    }

    fn table(&self, t: &TableDef) -> bool {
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
