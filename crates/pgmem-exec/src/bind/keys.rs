//! The keys written in one table or column definition (`transformIndexConstraints`).

use pgmem_ir::{TableConstraint, TableConstraintKind as K};

/// Puts the constraints of one definition in the order Postgres creates them: the others, the keys
/// (the primary key first), the foreign keys. A key whose index would be the same as an earlier
/// one's is dropped; its name goes to that key when it has none.
pub(crate) fn merge_keys(constraints: Vec<TableConstraint>) -> Vec<TableConstraint> {
    let (foreign_keys, rest): (Vec<_>, Vec<_>) = constraints.into_iter().partition(|c| matches!(c.kind, K::ForeignKey { .. }));
    let (mut keys, mut out): (Vec<_>, Vec<_>) =
        rest.into_iter().partition(|c| matches!(c.kind, K::PrimaryKey(_) | K::Unique { .. } | K::Temporal { .. } | K::Exclude { .. }));
    keys.sort_by_key(|c| !is_primary(c));
    let mut kept: Vec<TableConstraint> = Vec::new();
    for key in keys {
        match kept.iter_mut().find(|k| same_index(k, &key)) {
            Some(prior) => {
                if prior.name.is_none() {
                    prior.name = key.name;
                }
            }
            None => kept.push(key),
        }
    }
    out.extend(kept);
    out.extend(foreign_keys);
    out
}

fn is_primary(c: &TableConstraint) -> bool {
    matches!(c.kind, K::PrimaryKey(_) | K::Temporal { primary: true, .. })
}

/// Whether two keys get the same index. Storage parameters do not count, and a second primary key
/// is never the same (it is an error).
fn same_index(a: &TableConstraint, b: &TableConstraint) -> bool {
    let timing = |c: &TableConstraint| (c.timing.deferrable, c.timing.initially_deferred);
    let same_kind = match (&a.kind, &b.kind) {
        (K::PrimaryKey(a), K::Unique { columns, nulls_not_distinct: false }) => a == columns,
        (K::Unique { .. }, K::Unique { .. }) => a.kind == b.kind,
        (K::Temporal { columns: a, .. }, K::Temporal { primary: false, columns: b }) => a == b,
        (
            K::Exclude { method: am, elements: ae, opclasses: ao, predicate: ap },
            K::Exclude { method: bm, elements: be, opclasses: bo, predicate: bp },
        ) => am.as_deref().unwrap_or("btree") == bm.as_deref().unwrap_or("btree") && ae == be && ao == bo && ap == bp,
        _ => false,
    };
    same_kind && a.include == b.include && timing(a) == timing(b)
}
