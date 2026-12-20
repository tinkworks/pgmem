//! Merging a transaction's DDL into a catalog other transactions changed since it started.
//!
//! A transaction works on a copy of the committed catalog. When another transaction commits
//! DDL first, the committer's copy is stale. Most of the time the two created unrelated objects
//! (two `CREATE TABLE`s with different names), which Postgres lets both commit, so the
//! committer's changes are replayed onto the current catalog. That is done only when the two
//! are proven independent; anything else is a conflict, and the committer fails with 40001:
//!
//! - neither side dropped anything, and no object was changed by both;
//! - neither side's new or changed objects refer to an object the other side changed, and the
//!   committer's rows were not written to one (a table the other side altered, with the
//!   committer's rows written under the old definition, is a conflict). "Refers to" is
//!   conservative: the changed object's name or OID appears as a word in the other side's new
//!   or changed objects (their `Debug` text), so an unrelated table named like a word in a
//!   definition costs a retry, never a wrong catalog;
//! - the current catalog's new row security or partitions do not attach to a table the
//!   committer wrote rows to;
//! - after the merge every name is still unique in its namespace (relations with indexes,
//!   types with the row and array types, functions by signature, statistics, casts, triggers
//!   and policies), and no parent gained a partition from both sides;
//! - the whole-catalog lists (role members, default privileges, inheritance) changed on one side
//!   only. Grants are merged by (object, grantee, grantor).

use super::{BTreeMap, Catalog, Grant, Oid};
use std::collections::BTreeSet;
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

/// The names and OIDs an object is referred to by.
trait Tokens {
    fn tokens(&self, _out: &mut Vec<String>) {}
}

macro_rules! tokens {
    ($($t:ty => |$x:ident, $out:ident| $body:expr),* $(,)?) => {
        $(impl Tokens for $t { fn tokens(&self, $out: &mut Vec<String>) { let $x = self; $body } })*
    };
}

tokens!(
    super::QualName => |k, out| out.push(k.name.clone()),
    Oid => |k, out| out.push(k.to_string()),
    String => |k, out| out.push(k.clone()),
    (String, Oid) => |k, out| out.push(k.1.to_string()),
    (Oid, Oid, i32) => |k, out| out.push(k.1.to_string()),
    Arc<super::TableDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::ViewDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::SequenceDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::TypeDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string(), t.array_oid.to_string()]),
    Arc<super::FunctionDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::TriggerDef> => |t, out| out.push(t.oid.to_string()),
    Arc<super::StatisticsDef> => |t, out| out.push(t.oid.to_string()),
    Arc<super::CastDef> => |t, out| out.push(t.oid.to_string()),
    Arc<super::PolicyDef> => |t, out| out.push(t.oid.to_string()),
    Arc<super::RoleDef> => |_t, _out| {},
    super::SchemaDef => |t, out| out.push(t.name.clone()),
    super::PartitionKey => |_t, _out| {},
    super::PartitionOf => |_t, _out| {},
    super::ExtensionDef => |_t, _out| {},
    super::ExtMember => |_t, _out| {},
    Vec<String> => |_t, _out| {},
    (bool, bool) => |_t, _out| {},
);

/// What one side of a merge added or changed since the base: the `Debug` text of each new or
/// changed object, and the names and OIDs of the existing objects it changed.
#[derive(Default)]
struct Delta {
    texts: Vec<String>,
    tokens: Vec<String>,
}

impl Delta {
    fn track<K: Ord + Tokens, V: Same + Tokens + std::fmt::Debug>(&mut self, base: &BTreeMap<K, V>, side: &BTreeMap<K, V>) {
        for (k, v) in side {
            match base.get(k) {
                Some(b) if b.same(v) => {}
                Some(_) => {
                    self.texts.push(format!("{v:?}"));
                    k.tokens(&mut self.tokens);
                    v.tokens(&mut self.tokens);
                }
                None => self.texts.push(format!("{v:?}")),
            }
        }
    }

    /// Whether this side's new or changed objects mention something `other` changed.
    fn mentions(&self, other: &Delta) -> bool {
        self.texts.iter().any(|t| other.tokens.iter().any(|w| mentions(t, w)))
    }
}

/// Whether `word` occurs in `text` as a whole word (not inside a longer identifier or number).
fn mentions(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word)
        .any(|(i, _)| !text[..i].chars().next_back().is_some_and(is_word) && !text[i + word.len()..].chars().next().is_some_and(is_word))
}

/// Replays `ours`' changes against `base` onto `out` (a copy of the current catalog).
/// False if the two sides conflict: either dropped a key, both changed one, or both took a
/// new key.
fn map<K: Ord + Clone, V: Same + Clone>(
    base: &BTreeMap<K, V>,
    ours: &BTreeMap<K, V>,
    cur: &BTreeMap<K, V>,
    out: &mut BTreeMap<K, V>,
) -> bool {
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

/// Grants merged per (object, grantee, grantor): an entry one side added, changed or removed
/// is taken, one both sides changed differently is a conflict.
fn grants(base: &[Grant], ours: &[Grant], cur: &[Grant], out: &mut Vec<Grant>) -> bool {
    let same_key = |a: &Grant, b: &Grant| a.object == b.object && a.grantee == b.grantee && a.grantor == b.grantor;
    let mut keys: Vec<&Grant> = Vec::new();
    for g in base.iter().chain(ours).chain(cur) {
        if !keys.iter().any(|k| same_key(k, g)) {
            keys.push(g);
        }
    }
    let mut merged = Vec::new();
    for k in keys {
        let get = |l: &[Grant]| l.iter().find(|g| same_key(g, k)).cloned();
        let (b, o, c) = (get(base), get(ours), get(cur));
        let pick = if o == b {
            c
        } else if c == b || c == o {
            o
        } else {
            return false;
        };
        merged.extend(pick);
    }
    *out = merged;
    true
}

impl Catalog {
    /// This (the transaction's) catalog's changes since `base`, applied to `cur`, provided the
    /// two are independent (see the module comment); `None` otherwise. `written` are the
    /// tables the transaction wrote rows to. OIDs come from a counter the catalogs share, so
    /// the new objects of both sides never collide.
    pub fn rebase(&self, base: &Catalog, cur: &Catalog, written: &BTreeSet<Oid>) -> Option<Catalog> {
        let mut out = cur.clone();
        let (mut mine, mut theirs) = (Delta::default(), Delta::default());
        mine.track(&base.schemas, &self.schemas);
        theirs.track(&base.schemas, &cur.schemas);
        mine.track(&base.tables, &self.tables);
        theirs.track(&base.tables, &cur.tables);
        mine.track(&base.views, &self.views);
        theirs.track(&base.views, &cur.views);
        mine.track(&base.sequences, &self.sequences);
        theirs.track(&base.sequences, &cur.sequences);
        mine.track(&base.types, &self.types);
        theirs.track(&base.types, &cur.types);
        mine.track(&base.functions, &self.functions);
        theirs.track(&base.functions, &cur.functions);
        mine.track(&base.triggers, &self.triggers);
        theirs.track(&base.triggers, &cur.triggers);
        mine.track(&base.statistics, &self.statistics);
        theirs.track(&base.statistics, &cur.statistics);
        mine.track(&base.casts, &self.casts);
        theirs.track(&base.casts, &cur.casts);
        mine.track(&base.roles, &self.roles);
        theirs.track(&base.roles, &cur.roles);
        mine.track(&base.db_role_settings, &self.db_role_settings);
        theirs.track(&base.db_role_settings, &cur.db_role_settings);
        mine.track(&base.owners, &self.owners);
        theirs.track(&base.owners, &cur.owners);
        mine.track(&base.extensions, &self.extensions);
        theirs.track(&base.extensions, &cur.extensions);
        mine.track(&base.ext_members, &self.ext_members);
        theirs.track(&base.ext_members, &cur.ext_members);
        mine.track(&base.comments, &self.comments);
        theirs.track(&base.comments, &cur.comments);
        mine.track(&base.partition_keys, &self.partition_keys);
        theirs.track(&base.partition_keys, &cur.partition_keys);
        mine.track(&base.partition_bounds, &self.partition_bounds);
        theirs.track(&base.partition_bounds, &cur.partition_bounds);
        mine.track(&base.policies, &self.policies);
        theirs.track(&base.policies, &cur.policies);
        mine.track(&base.row_security, &self.row_security);
        theirs.track(&base.row_security, &cur.row_security);
        mine.track(&base.index_parents, &self.index_parents);
        theirs.track(&base.index_parents, &cur.index_parents);
        mine.track(&base.array_names, &self.array_names);
        theirs.track(&base.array_names, &cur.array_names);
        mine.tokens.extend(written.iter().map(Oid::to_string));
        if mine.mentions(&theirs) || theirs.mentions(&mine) || theirs.tokens.iter().any(|t| mine.tokens.contains(t)) {
            return None;
        }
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
            && grants(&base.grants, &self.grants, &cur.grants, &mut out.grants)
            && whole(&base.default_privileges, &self.default_privileges, &cur.default_privileges, &mut out.default_privileges)
            && whole(&base.inheritance, &self.inheritance, &cur.inheritance, &mut out.inheritance);
        (ok && !cur.attaches_to(base, written) && !self.partitions_of_same_parent(base, cur) && out.names_are_unique()).then_some(out)
    }

    /// Whether objects `self` (the current catalog) gained since `base` attach to a table
    /// `written` holds rows written without them.
    fn attaches_to(&self, base: &Catalog, written: &BTreeSet<Oid>) -> bool {
        self.triggers.iter().any(|(o, t)| !base.triggers.contains_key(o) && written.contains(&t.table))
            || self.policies.iter().any(|(o, p)| !base.policies.contains_key(o) && written.contains(&p.table))
            || self.statistics.iter().any(|(o, s)| !base.statistics.contains_key(o) && written.contains(&s.table))
            || self.row_security.keys().any(|o| !base.row_security.contains_key(o) && written.contains(o))
            || self.partition_bounds.iter().any(|(o, p)| {
                !base.partition_bounds.contains_key(o)
                    && base.table_by_oid(p.parent).is_some()
                    && !written.is_empty()
                    && (written.contains(&p.parent)
                        || written.iter().any(|w| self.partition_bounds.get(w).is_some_and(|c| c.parent == p.parent)))
            })
    }

    /// Whether `self` (the transaction's catalog) and `cur` both added a partition to one parent.
    fn partitions_of_same_parent(&self, base: &Catalog, cur: &Catalog) -> bool {
        let parents = |c: &Catalog| -> BTreeSet<Oid> {
            c.partition_bounds.iter().filter(|(o, _)| !base.partition_bounds.contains_key(o)).map(|(_, p)| p.parent).collect()
        };
        !parents(self).is_disjoint(&parents(cur))
    }

    /// Whether every name is still unique in its namespace: relations (with indexes), types
    /// (with row and array types), functions by signature, statistics, casts, triggers and
    /// policies.
    fn names_are_unique(&self) -> bool {
        fn add(set: &mut BTreeSet<(String, String)>, schema: &str, name: &str) -> bool {
            set.insert((schema.to_owned(), name.to_owned()))
        }
        let mut relations = BTreeSet::new();
        let mut types = BTreeSet::new();
        let mut ok = true;
        for t in self.tables.values() {
            ok &= add(&mut relations, &t.schema, &t.name);
            ok &= add(&mut types, &t.schema, &t.name);
            ok &= add(&mut types, &t.schema, &self.array_type_name(t.oid, &t.name));
            for i in &t.indexes {
                ok &= add(&mut relations, &t.schema, &i.name);
            }
        }
        for v in self.views.values() {
            ok &= add(&mut relations, &v.schema, &v.name);
            ok &= add(&mut types, &v.schema, &v.name);
            ok &= add(&mut types, &v.schema, &self.array_type_name(v.oid, &v.name));
        }
        for s in self.sequences.values() {
            ok &= add(&mut relations, &s.schema, &s.name);
        }
        for t in self.types.values() {
            ok &= add(&mut types, &t.schema, &t.name);
            ok &= add(&mut types, &t.schema, &self.array_type_name(t.oid, &t.name));
        }
        let mut seen = BTreeSet::new();
        for f in self.functions.values() {
            ok &= seen.insert(format!("fn {}.{}{:?}", f.schema, f.name, f.input_types()));
        }
        for s in self.statistics.values() {
            ok &= seen.insert(format!("stat {}.{}", s.schema, s.name));
        }
        for c in self.casts.values() {
            ok &= seen.insert(format!("cast {:?}->{:?}", c.source, c.target));
        }
        for t in self.triggers.values() {
            ok &= seen.insert(format!("trigger {} {}", t.table, t.name));
        }
        for p in self.policies.values() {
            ok &= seen.insert(format!("policy {} {}", p.table, p.name));
        }
        ok
    }
}
