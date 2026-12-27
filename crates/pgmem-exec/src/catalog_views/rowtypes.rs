//! The row types of the system catalogs and views. Postgres gives every relation one, and an
//! array type over it, whether pgmem models the relation or not.

use super::{Def, Spec, system_relation};
use pgmem_types::usertype::{Field, UserKind, UserType};
use std::sync::{Arc, OnceLock};

/// Recorded from Postgres 18, by type OID: schema, relation, its OID, its row type's, the
/// array type's, and for a relation pgmem does not model its columns (a [`Spec`]).
const SYSTEM_ROWTYPES: &str = include_str!("system_rowtypes.tsv");

/// The row type of every system relation.
pub fn system_row_types() -> &'static [Arc<UserType>] {
    static TYPES: OnceLock<Vec<Arc<UserType>>> = OnceLock::new();
    TYPES.get_or_init(|| SYSTEM_ROWTYPES.lines().filter_map(row_type).map(Arc::new).collect())
}

fn row_type(line: &str) -> Option<UserType> {
    let mut it = line.split('\t');
    let (schema, name) = (it.next()?, it.next()?);
    let mut oid = || it.next()?.parse().ok();
    let (relid, oid, array_oid) = (oid()?, oid()?, oid()?);
    let spec = system_relation(Some(schema), name).map_or_else(|| it.next().unwrap_or(""), |d| d.spec);
    let fields = Spec::parse(spec)
        .columns()
        .into_iter()
        .map(|(name, ty)| Field { id: 0, name, ty, typmod: -1, collation: None, ndims: 0 })
        .collect();
    Some(UserType { oid, array_oid, name: name.to_owned(), schema: schema.to_owned(), kind: UserKind::Composite { fields, relid } })
}

/// The OID of a modeled system relation's row type (`pg_class.reltype`).
pub fn row_type_of(d: &Def) -> u32 {
    system_row_types().iter().find(|t| t.schema == d.schema && t.name == d.name).map_or(0, |t| t.oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_system_relation_has_a_recorded_row_type() {
        assert_eq!(system_row_types().len(), 213);
        for t in system_row_types() {
            assert!(!t.fields().is_empty(), "{} has no columns", t.name);
        }
        for d in super::super::defs() {
            let t = system_row_types().iter().find(|t| t.oid == row_type_of(d)).unwrap_or_else(|| panic!("no row type for {}", d.name));
            assert!(matches!(t.kind, UserKind::Composite { relid, .. } if relid == d.oid), "{} has another OID", d.name);
        }
    }
}
