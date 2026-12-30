//! The domains of `information_schema`, the types of its views' columns. PostgreSQL's `initdb` creates them,
//! so a catalog doesn't hold them: [`domain_def`] finds these too.

use crate::catalog_views::{builtin_type, builtin_types};
use pgmem_catalog::{Catalog, DomainCheck, INFORMATION_SCHEMA, Oid, TypeDef, TypeDefKind};
use pgmem_ir::Statement;
use pgmem_types::Type;
use std::sync::{Arc, OnceLock};

/// Their constraints and defaults, from PostgreSQL's `information_schema.sql`. The rest is in `pg_type.tsv`.
const CLAUSES: &str = "
    CREATE DOMAIN cardinal_number AS integer CONSTRAINT cardinal_number_domain_check CHECK (value >= 0);
    CREATE DOMAIN time_stamp AS timestamp(2) with time zone DEFAULT now()::timestamp(2) with time zone;
    CREATE DOMAIN yes_or_no AS character varying(3) CONSTRAINT yes_or_no_check CHECK (value IN ('YES', 'NO'));
";

/// `pg_constraint.oid` of the CHECK constraints, recorded from PostgreSQL 18.
const CHECK_OIDS: &[(&str, Oid)] = &[("cardinal_number_domain_check", 13_288), ("yes_or_no_check", 13_301)];

pub(crate) fn system_domains() -> &'static [Arc<TypeDef>] {
    static DOMAINS: OnceLock<Vec<Arc<TypeDef>>> = OnceLock::new();
    DOMAINS.get_or_init(|| {
        let clauses = pgmem_parse::parse(CLAUSES).unwrap_or_default();
        builtin_types().iter().filter_map(|t| domain(t.oid(), &clauses)).map(Arc::new).collect()
    })
}

fn domain(oid: Oid, clauses: &[Statement]) -> Option<TypeDef> {
    let t = builtin_type(oid)?;
    let (base, typmod) = t.domain_base()?;
    let written = clauses.iter().find_map(|s| match s {
        Statement::CreateDomain(d) if d.name.base() == t.name() => Some(d),
        _ => None,
    });
    let check = |(name, expr): &(Option<String>, pgmem_ir::Expr)| {
        let name = name.clone().unwrap_or_default();
        let oid = CHECK_OIDS.iter().find(|(n, _)| *n == name).map_or(0, |(_, oid)| *oid);
        DomainCheck { oid, name, expr: expr.clone(), validated: true }
    };
    Some(TypeDef {
        oid,
        array_oid: t.array_oid(),
        schema: INFORMATION_SCHEMA.to_owned(),
        name: t.name().to_owned(),
        kind: TypeDefKind::Domain {
            base: Type::from_oid(base.oid())?,
            typmod,
            not_null: None,
            default: written.and_then(|d| d.default.clone()),
            typdefault: t.default().map(str::to_owned),
            checks: written.map(|d| d.checks.iter().map(check).collect()).unwrap_or_default(),
            collation: t.collation(),
            ndims: 0,
        },
    })
}

/// The type `oid` of `catalog`, or the domain of `information_schema` that it is.
pub(crate) fn domain_def(catalog: &Catalog, oid: Oid) -> Option<&Arc<TypeDef>> {
    catalog.type_by_oid(oid).or_else(|| system_domains().iter().find(|t| t.oid == oid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_has_its_base_type_and_clauses() {
        let found = system_domains().iter().map(|t| {
            let TypeDefKind::Domain { base, typmod, default, checks, collation, .. } = &t.kind else { panic!("{} is no domain", t.name) };
            let checks: Vec<_> = checks.iter().map(|c| (c.oid, c.name.as_str())).collect();
            (t.name.as_str(), t.oid, t.array_oid, base.clone(), *typmod, default.is_some(), checks, *collation)
        });
        assert_eq!(
            found.collect::<Vec<_>>(),
            [
                ("cardinal_number", 13_287, 13_286, Type::Int4, -1, false, vec![(13_288, "cardinal_number_domain_check")], 0),
                ("character_data", 13_290, 13_289, Type::Varchar, -1, false, vec![], 950),
                ("sql_identifier", 13_292, 13_291, Type::Name, -1, false, vec![], 950),
                ("time_stamp", 13_298, 13_297, Type::Timestamptz, 2, true, vec![], 0),
                ("yes_or_no", 13_300, 13_299, Type::Varchar, 7, false, vec![(13_301, "yes_or_no_check")], 950),
            ]
        );
    }
}
