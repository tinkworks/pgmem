//! Merging a transaction's DDL into a catalog other transactions changed since it started.
//!
//! A transaction works on a copy of the committed catalog. When another transaction commits
//! DDL first, the committer's copy is stale, but most of the time the two changed unrelated
//! objects (two `CREATE TABLE`s with different names), which Postgres lets both commit. The
//! merge is three-way, per object: what the transaction changed relative to its base is
//! replayed onto the current catalog, provided the current catalog did not change the same
//! objects. It stays conservative: dropping an object on either side, or any object both sides
//! changed, is a conflict, and the committer fails with 40001 as before.

use super::{BTreeMap, Catalog};
use std::sync::Arc;

/// Equality that is free for the common case of two handles on the same allocation.
trait Same {
    fn same(&self, other: &Self) -> bool;
}

impl<T: PartialEq> Same for Arc<T> {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(self, other) || **self == **other
    }
}

macro_rules! plain_same {
    ($($t:ty),*) => { $(impl Same for $t { fn same(&self, other: &Self) -> bool { self == other } })* };
}

plain_same!(
    super::SchemaDef,
    super::PartitionKey,
    super::PartitionOf,
    super::ExtensionDef,
    super::ExtMember,
    String,
    super::Oid,
    Vec<String>,
    (bool, bool)
);

/// Replays `ours`' changes against `base` onto `out` (a copy of the current catalog).
/// False if the two sides conflict.
fn map<K: Ord + Clone, V: Same + Clone>(
    base: &BTreeMap<K, V>,
    ours: &BTreeMap<K, V>,
    cur: &BTreeMap<K, V>,
    out: &mut BTreeMap<K, V>,
) -> bool {
    // Nothing either side dropped.
    if base.keys().any(|k| !ours.contains_key(k) || !cur.contains_key(k)) {
        return false;
    }
    for (k, o) in ours {
        match base.get(k) {
            Some(b) if b.same(o) => {}
            Some(b) => {
                if !cur.get(k).is_some_and(|c| c.same(b)) {
                    return false;
                }
                out.insert(k.clone(), o.clone());
            }
            None => {
                // A new name: taken meanwhile by another transaction's object.
                if cur.contains_key(k) {
                    return false;
                }
                out.insert(k.clone(), o.clone());
            }
        }
    }
    true
}

/// A field that is not keyed per object: one side may change it, not both.
fn whole<T: PartialEq + Clone>(base: &T, ours: &T, cur: &T, out: &mut T) -> bool {
    if ours == base {
        return true;
    }
    if cur == base {
        *out = ours.clone();
        return true;
    }
    false
}

impl Catalog {
    /// This (the transaction's) catalog's changes since `base`, applied to `cur`; `None` if the
    /// two changed the same objects or either dropped one. OIDs come from a counter the
    /// catalogs share, so the new objects of both sides never collide.
    pub fn rebase(&self, base: &Catalog, cur: &Catalog) -> Option<Catalog> {
        let mut out = cur.clone();
        let ok = map(&base.schemas, &self.schemas, &cur.schemas, &mut out.schemas)
            && map(&base.tables, &self.tables, &cur.tables, &mut out.tables)
            && map(&base.views, &self.views, &cur.views, &mut out.views)
            && map(&base.sequences, &self.sequences, &cur.sequences, &mut out.sequences)
            && map(&base.types, &self.types, &cur.types, &mut out.types)
            && map(&base.functions, &self.functions, &cur.functions, &mut out.functions)
            && map(&base.triggers, &self.triggers, &cur.triggers, &mut out.triggers)
            && map(&base.statistics, &self.statistics, &cur.statistics, &mut out.statistics)
            && map(&base.casts, &self.casts, &cur.casts, &mut out.casts)
            && map(&base.roles, &self.roles, &cur.roles, &mut out.roles)
            && map(&base.db_role_settings, &self.db_role_settings, &cur.db_role_settings, &mut out.db_role_settings)
            && map(&base.owners, &self.owners, &cur.owners, &mut out.owners)
            && map(&base.extensions, &self.extensions, &cur.extensions, &mut out.extensions)
            && map(&base.ext_members, &self.ext_members, &cur.ext_members, &mut out.ext_members)
            && map(&base.comments, &self.comments, &cur.comments, &mut out.comments)
            && map(&base.partition_keys, &self.partition_keys, &cur.partition_keys, &mut out.partition_keys)
            && map(&base.partition_bounds, &self.partition_bounds, &cur.partition_bounds, &mut out.partition_bounds)
            && map(&base.policies, &self.policies, &cur.policies, &mut out.policies)
            && map(&base.row_security, &self.row_security, &cur.row_security, &mut out.row_security)
            && map(&base.index_parents, &self.index_parents, &cur.index_parents, &mut out.index_parents)
            && map(&base.array_names, &self.array_names, &cur.array_names, &mut out.array_names)
            && whole(&base.members, &self.members, &cur.members, &mut out.members)
            && whole(&base.grants, &self.grants, &cur.grants, &mut out.grants)
            && whole(&base.default_privileges, &self.default_privileges, &cur.default_privileges, &mut out.default_privileges)
            && whole(&base.inheritance, &self.inheritance, &cur.inheritance, &mut out.inheritance);
        ok.then_some(out)
    }
}
