//! Merging a transaction's DDL into a catalog other transactions changed since it started.
//!
//! A transaction works on a copy of the committed catalog. When another transaction commits
//! DDL first, the committer's copy ("ours") is stale against the current catalog ("theirs").
//! Replaying ours' changes onto theirs is a guess that the two do not interact, so it is made
//! only when one of two things is proven, and everything else stays a conflict (`40001`, as
//! before any merge existed). Failing too often costs a test a retry; committing a catalog or
//! rows no serial order could produce is worse.
//!
//! The merge happens only if neither side dropped anything, no object was changed by both, and
//!
//! 1. *theirs only added objects that attach to nothing that existed*: no existing object
//!    changed (a definition, trigger, policy, foreign key, parent link, grant, comment, owner,
//!    row security of an existing object), none of the added objects mention an existing
//!    object by name or OID, and role members, default privileges and inheritance are as in
//!    the base; or
//! 2. *ours wrote no existing table and refers to nothing theirs changed*: none of the objects
//!    ours added or changed mentions (by name or OID, old names included) an object theirs
//!    added or changed, theirs does not mention one ours changed, and theirs left role
//!    members, default privileges and inheritance alone.
//!
//! "Mentions" is textual: a word of the other side's `Debug` text equals the name or OID of the
//! object, so an unrelated object whose name appears as a word costs a retry, never a wrong
//! catalog. Whatever a side changed in role members or default privileges is a conflict (they
//! decide how objects of the other side would have been created), and so is ours changing
//! inheritance when case 2 is the only proof. After the merge every name must still be unique
//! in its namespace and no parent may have gained a partition from both sides.
//!
//! Every field of [`Catalog`] is destructured below without a `..`, and each is handled by
//! name: a new catalog field does not compile until someone decides how it merges.

use super::{BTreeMap, Catalog, Grant, GrantObject, Oid};
use std::collections::{BTreeSet, HashSet};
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

/// The names and OIDs a key refers to.
trait KeyTokens {
    fn tokens(&self, out: &mut Vec<String>);
    /// The OIDs of objects the key is about (an owner entry's object, a comment's object).
    fn oids(&self, _out: &mut Vec<Oid>) {}
}

impl KeyTokens for super::QualName {
    fn tokens(&self, out: &mut Vec<String>) {
        out.push(self.name.clone());
    }
}
impl KeyTokens for Oid {
    fn tokens(&self, out: &mut Vec<String>) {
        out.push(self.to_string());
    }
    fn oids(&self, out: &mut Vec<Oid>) {
        out.push(*self);
    }
}
impl KeyTokens for String {
    fn tokens(&self, out: &mut Vec<String>) {
        out.push(self.clone());
    }
}
impl KeyTokens for (String, Oid) {
    fn tokens(&self, out: &mut Vec<String>) {
        out.extend([self.0.clone(), self.1.to_string()]);
    }
}
impl KeyTokens for (Oid, Oid, i32) {
    fn tokens(&self, out: &mut Vec<String>) {
        out.push(self.1.to_string());
    }
    fn oids(&self, out: &mut Vec<Oid>) {
        out.push(self.1);
    }
}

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
    Arc<super::TableDef> => |t, out| {
        out.extend([t.name.clone(), t.oid.to_string()]);
        for i in &t.indexes {
            out.extend([i.name.clone(), i.oid.to_string()]);
        }
    },
    Arc<super::ViewDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::SequenceDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::TypeDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string(), t.array_oid.to_string()]),
    Arc<super::FunctionDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::TriggerDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::StatisticsDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::CastDef> => |t, out| out.push(t.oid.to_string()),
    Arc<super::PolicyDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    Arc<super::RoleDef> => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    super::SchemaDef => |t, out| out.extend([t.name.clone(), t.oid.to_string()]),
    super::PartitionKey => |_t, _out| {},
    super::PartitionOf => |t, out| out.push(t.parent.to_string()),
    super::ExtensionDef => |_t, _out| {},
    super::ExtMember => |_t, _out| {},
    String => |_t, _out| {},
    Oid => |_t, _out| {},
    Vec<String> => |_t, _out| {},
    (bool, bool) => |_t, _out| {},
);

/// What exists in the base: every name and OID an added object could refer to.
struct Existing {
    oids: BTreeSet<Oid>,
    tokens: WordSet,
}

impl Existing {
    fn of(base: &Catalog) -> Existing {
        let mut tokens = Vec::new();
        let mut oids = BTreeSet::new();
        for t in base.tables.values() {
            Tokens::tokens(t, &mut tokens);
            oids.insert(t.oid);
            oids.extend(t.indexes.iter().map(|i| i.oid));
        }
        for v in base.views.values() {
            Tokens::tokens(v, &mut tokens);
            oids.insert(v.oid);
        }
        for s in base.sequences.values() {
            Tokens::tokens(s, &mut tokens);
            oids.insert(s.oid);
        }
        for t in base.types.values() {
            Tokens::tokens(t, &mut tokens);
            oids.extend([t.oid, t.array_oid]);
        }
        for f in base.functions.values() {
            Tokens::tokens(f, &mut tokens);
            oids.insert(f.oid);
        }
        for t in base.triggers.values() {
            Tokens::tokens(t, &mut tokens);
            oids.insert(t.oid);
        }
        for s in base.statistics.values() {
            Tokens::tokens(s, &mut tokens);
            oids.insert(s.oid);
        }
        for c in base.casts.values() {
            Tokens::tokens(c, &mut tokens);
            oids.insert(c.oid);
        }
        for p in base.policies.values() {
            Tokens::tokens(p, &mut tokens);
            oids.insert(p.oid);
        }
        oids.extend(base.schemas.values().map(|s| s.oid));
        oids.extend(base.roles.values().map(|r| r.oid));
        Existing { oids, tokens: WordSet::new(tokens) }
    }
}

/// A set of names and OIDs to look for as whole words in text.
struct WordSet {
    words: HashSet<String>,
    /// Tokens that are not a single word (a quoted name with a space): found by substring.
    odd: Vec<String>,
}

impl WordSet {
    fn new(tokens: Vec<String>) -> WordSet {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let (words, odd): (Vec<_>, Vec<_>) = tokens.into_iter().filter(|t| !t.is_empty()).partition(|t| t.chars().all(is_word));
        WordSet { words: words.into_iter().collect(), odd }
    }

    fn found_in(&self, text: &str) -> bool {
        text.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| self.words.contains(w))
            || self.odd.iter().any(|o| text.contains(o.as_str()))
    }
}

/// What one side of a merge changed since the base.
#[derive(Default)]
struct Delta {
    /// The `Debug` text of each object added or changed.
    texts: Vec<String>,
    /// The names and OIDs of what was added or changed (old names of what was changed too).
    tokens: Vec<String>,
    /// Something that existed was changed or removed, an added object mentions something that
    /// existed, or a change is of a kind that cannot be called independent.
    attaches: bool,
}

impl Delta {
    fn track<K: Ord + KeyTokens, V: Same + Tokens + std::fmt::Debug>(
        &mut self,
        base: &BTreeMap<K, V>,
        side: &BTreeMap<K, V>,
        existing: &Existing,
    ) {
        for (k, v) in side {
            let text = format!("{v:?}");
            match base.get(k) {
                Some(b) if b.same(v) => continue,
                Some(b) => {
                    self.attaches = true;
                    b.tokens(&mut self.tokens);
                }
                None => {
                    self.attaches |= existing.tokens.found_in(&text);
                    let mut keyed = Vec::new();
                    k.oids(&mut keyed);
                    self.attaches |= keyed.iter().any(|o| existing.oids.contains(o));
                }
            }
            k.tokens(&mut self.tokens);
            v.tokens(&mut self.tokens);
            self.texts.push(text);
        }
    }

    /// Whether this side's added or changed objects mention something `other` added or changed.
    fn mentions(&self, other: &Delta) -> bool {
        let tokens = WordSet::new(other.tokens.clone());
        self.texts.iter().any(|t| tokens.found_in(t))
    }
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

fn same_key(a: &Grant, b: &Grant) -> bool {
    a.object == b.object && a.grantee == b.grantee && a.grantor == b.grantor
}

/// Grants merged per (object, grantee, grantor): an entry one side added, changed or removed
/// is taken, one both sides changed differently is a conflict.
fn grants(base: &[Grant], ours: &[Grant], cur: &[Grant], out: &mut Vec<Grant>) -> bool {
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

/// Tracks the grants a side added, changed or removed. A grant on an object that existed (or
/// on the database) attaches; one on an object the side created does not.
fn track_grants(
    base: &[Grant],
    side: &[Grant],
    existing: &Existing,
    base_schemas: &BTreeMap<String, super::SchemaDef>,
    base_catalog: &Catalog,
    d: &mut Delta,
) {
    let note = |g: &Grant, d: &mut Delta| {
        d.texts.push(format!("{g:?}"));
        match &g.object {
            GrantObject::Relation(o) | GrantObject::Column(o, _) => {
                d.tokens.push(o.to_string());
                if let Some(r) = base_catalog.relation_by_oid(*o) {
                    d.tokens.push(r.name().to_owned());
                }
            }
            GrantObject::Function(o) | GrantObject::Type(o) => d.tokens.push(o.to_string()),
            GrantObject::Schema(s) => d.tokens.push(s.clone()),
            GrantObject::Database => {}
        }
    };
    let refers_to_existing = |g: &Grant| match &g.object {
        GrantObject::Relation(o) | GrantObject::Column(o, _) | GrantObject::Function(o) | GrantObject::Type(o) => existing.oids.contains(o),
        GrantObject::Schema(s) => base_schemas.contains_key(s),
        GrantObject::Database => true,
    };
    for g in base {
        if !side.iter().any(|s| s == g) {
            d.attaches = true;
            note(g, d);
        }
    }
    for g in side {
        if !base.iter().any(|b| b == g) {
            d.attaches |= refers_to_existing(g) || base.iter().any(|b| same_key(b, g));
            note(g, d);
        }
    }
}

impl Catalog {
    /// This (the transaction's) catalog's changes since `base`, applied to `cur`, provided the
    /// two are proven independent (see the module comment); `None` otherwise. `written` are the
    /// tables the transaction wrote rows to. OIDs come from a counter the catalogs share, so
    /// the new objects of both sides never collide.
    pub fn rebase(&self, base: &Catalog, cur: &Catalog, written: &BTreeSet<Oid>) -> Option<Catalog> {
        // Every field is named, with no `..`: see the module comment.
        let Catalog {
            schemas: b_schemas,
            tables: b_tables,
            views: b_views,
            sequences: b_sequences,
            types: b_types,
            functions: b_functions,
            triggers: b_triggers,
            statistics: b_statistics,
            casts: b_casts,
            roles: b_roles,
            db_role_settings: b_db_role_settings,
            owners: b_owners,
            extensions: b_extensions,
            ext_members: b_ext_members,
            comments: b_comments,
            partition_keys: b_partition_keys,
            partition_bounds: b_partition_bounds,
            policies: b_policies,
            row_security: b_row_security,
            index_parents: b_index_parents,
            array_names: b_array_names,
            members: b_members,
            grants: b_grants,
            default_privileges: b_default_privileges,
            inheritance: b_inheritance,
            next_oid: _,
        } = base;
        let Catalog {
            schemas: o_schemas,
            tables: o_tables,
            views: o_views,
            sequences: o_sequences,
            types: o_types,
            functions: o_functions,
            triggers: o_triggers,
            statistics: o_statistics,
            casts: o_casts,
            roles: o_roles,
            db_role_settings: o_db_role_settings,
            owners: o_owners,
            extensions: o_extensions,
            ext_members: o_ext_members,
            comments: o_comments,
            partition_keys: o_partition_keys,
            partition_bounds: o_partition_bounds,
            policies: o_policies,
            row_security: o_row_security,
            index_parents: o_index_parents,
            array_names: o_array_names,
            members: o_members,
            grants: o_grants,
            default_privileges: o_default_privileges,
            inheritance: o_inheritance,
            next_oid: _,
        } = self;
        let Catalog {
            schemas: c_schemas,
            tables: c_tables,
            views: c_views,
            sequences: c_sequences,
            types: c_types,
            functions: c_functions,
            triggers: c_triggers,
            statistics: c_statistics,
            casts: c_casts,
            roles: c_roles,
            db_role_settings: c_db_role_settings,
            owners: c_owners,
            extensions: c_extensions,
            ext_members: c_ext_members,
            comments: c_comments,
            partition_keys: c_partition_keys,
            partition_bounds: c_partition_bounds,
            policies: c_policies,
            row_security: c_row_security,
            index_parents: c_index_parents,
            array_names: c_array_names,
            members: c_members,
            grants: c_grants,
            default_privileges: c_default_privileges,
            inheritance: c_inheritance,
            next_oid: _,
        } = cur;

        let existing = Existing::of(base);
        let (mut mine, mut theirs) = (Delta::default(), Delta::default());
        let mut out = cur.clone();
        if !map(b_schemas, o_schemas, c_schemas, &mut out.schemas) {
            return None;
        }
        mine.track(b_schemas, o_schemas, &existing);
        theirs.track(b_schemas, c_schemas, &existing);
        if !map(b_tables, o_tables, c_tables, &mut out.tables) {
            return None;
        }
        mine.track(b_tables, o_tables, &existing);
        theirs.track(b_tables, c_tables, &existing);
        if !map(b_views, o_views, c_views, &mut out.views) {
            return None;
        }
        mine.track(b_views, o_views, &existing);
        theirs.track(b_views, c_views, &existing);
        if !map(b_sequences, o_sequences, c_sequences, &mut out.sequences) {
            return None;
        }
        mine.track(b_sequences, o_sequences, &existing);
        theirs.track(b_sequences, c_sequences, &existing);
        if !map(b_types, o_types, c_types, &mut out.types) {
            return None;
        }
        mine.track(b_types, o_types, &existing);
        theirs.track(b_types, c_types, &existing);
        if !map(b_functions, o_functions, c_functions, &mut out.functions) {
            return None;
        }
        mine.track(b_functions, o_functions, &existing);
        theirs.track(b_functions, c_functions, &existing);
        if !map(b_triggers, o_triggers, c_triggers, &mut out.triggers) {
            return None;
        }
        mine.track(b_triggers, o_triggers, &existing);
        theirs.track(b_triggers, c_triggers, &existing);
        if !map(b_statistics, o_statistics, c_statistics, &mut out.statistics) {
            return None;
        }
        mine.track(b_statistics, o_statistics, &existing);
        theirs.track(b_statistics, c_statistics, &existing);
        if !map(b_casts, o_casts, c_casts, &mut out.casts) {
            return None;
        }
        mine.track(b_casts, o_casts, &existing);
        theirs.track(b_casts, c_casts, &existing);
        if !map(b_roles, o_roles, c_roles, &mut out.roles) {
            return None;
        }
        mine.track(b_roles, o_roles, &existing);
        theirs.track(b_roles, c_roles, &existing);
        if !map(b_db_role_settings, o_db_role_settings, c_db_role_settings, &mut out.db_role_settings) {
            return None;
        }
        mine.track(b_db_role_settings, o_db_role_settings, &existing);
        theirs.track(b_db_role_settings, c_db_role_settings, &existing);
        if !map(b_owners, o_owners, c_owners, &mut out.owners) {
            return None;
        }
        mine.track(b_owners, o_owners, &existing);
        theirs.track(b_owners, c_owners, &existing);
        if !map(b_extensions, o_extensions, c_extensions, &mut out.extensions) {
            return None;
        }
        mine.track(b_extensions, o_extensions, &existing);
        theirs.track(b_extensions, c_extensions, &existing);
        if !map(b_ext_members, o_ext_members, c_ext_members, &mut out.ext_members) {
            return None;
        }
        mine.track(b_ext_members, o_ext_members, &existing);
        theirs.track(b_ext_members, c_ext_members, &existing);
        if !map(b_comments, o_comments, c_comments, &mut out.comments) {
            return None;
        }
        mine.track(b_comments, o_comments, &existing);
        theirs.track(b_comments, c_comments, &existing);
        if !map(b_partition_keys, o_partition_keys, c_partition_keys, &mut out.partition_keys) {
            return None;
        }
        mine.track(b_partition_keys, o_partition_keys, &existing);
        theirs.track(b_partition_keys, c_partition_keys, &existing);
        if !map(b_partition_bounds, o_partition_bounds, c_partition_bounds, &mut out.partition_bounds) {
            return None;
        }
        mine.track(b_partition_bounds, o_partition_bounds, &existing);
        theirs.track(b_partition_bounds, c_partition_bounds, &existing);
        if !map(b_policies, o_policies, c_policies, &mut out.policies) {
            return None;
        }
        mine.track(b_policies, o_policies, &existing);
        theirs.track(b_policies, c_policies, &existing);
        if !map(b_row_security, o_row_security, c_row_security, &mut out.row_security) {
            return None;
        }
        mine.track(b_row_security, o_row_security, &existing);
        theirs.track(b_row_security, c_row_security, &existing);
        if !map(b_index_parents, o_index_parents, c_index_parents, &mut out.index_parents) {
            return None;
        }
        mine.track(b_index_parents, o_index_parents, &existing);
        theirs.track(b_index_parents, c_index_parents, &existing);
        if !map(b_array_names, o_array_names, c_array_names, &mut out.array_names) {
            return None;
        }
        mine.track(b_array_names, o_array_names, &existing);
        theirs.track(b_array_names, c_array_names, &existing);

        // Role members and default privileges decide how the other side's objects would have
        // been created; changing them on either side is a conflict.
        if o_members != b_members || o_default_privileges != b_default_privileges {
            return None;
        }
        let theirs_whole = c_members != b_members || c_default_privileges != b_default_privileges || c_inheritance != b_inheritance;
        theirs.attaches |= theirs_whole;
        if !grants(b_grants, o_grants, c_grants, &mut out.grants) {
            return None;
        }
        track_grants(b_grants, o_grants, &existing, b_schemas, base, &mut mine);
        track_grants(b_grants, c_grants, &existing, b_schemas, base, &mut theirs);
        if o_inheritance != b_inheritance {
            out.inheritance = o_inheritance.clone();
        }
        // Case 1: theirs only added objects that attach to nothing that existed.
        let unattached = !theirs.attaches;
        // Case 2: ours wrote no existing table and refers to nothing theirs changed.
        let wrote_existing = written.iter().any(|o| base.table_by_oid(*o).is_some());
        let apart =
            !wrote_existing && !theirs_whole && o_inheritance == b_inheritance && !mine.mentions(&theirs) && !theirs.mentions(&mine);
        ((unattached || apart) && !self.partitions_of_same_parent(base, cur) && out.names_are_unique()).then_some(out)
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
