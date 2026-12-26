//! Merging a transaction's DDL into a catalog other transactions changed since it started.
//!
//! A transaction works on a copy of the committed catalog. When another transaction commits
//! DDL first, the committer's copy ("ours") is stale against the current catalog ("theirs").
//! Replaying ours onto theirs is a guess that nothing ours read, wrote or referred to changed,
//! and the catalog does not record what a transaction read. So the guess is made only when
//! theirs cannot have changed anything ours knew: every difference between theirs and the base
//! is a **new object that refers to nothing outside itself**, and everything else is `40001`,
//! as before any merge existed. Failing too often costs a test a retry; committing a catalog or
//! rows no serial order could produce is worse.
//!
//! What theirs may have added, and nothing else (every other field must be equal to the base):
//!
//! - tables, with their indexes and constraints, in an existing schema or the session's own
//!   `pg_temp_N` schema (which may be new), and their array type names and owners;
//! - sequences (standalone, or owned by a column of an added table);
//! - grants on the added tables and sequences.
//!
//! Theirs may also have changed the owners of databases, which `CREATE` / `DROP DATABASE` and
//! `ALTER DATABASE ... OWNER TO` record: no object of ours refers to one. They merge per database,
//! unless ours changed the grants on the session's database while theirs changed its owner, who is
//! their grantor. When the owners are all that one side changed, whichever it is, the other side's
//! changes are kept whatever they are (drops, role members, ...), unless they removed, renamed or
//! replaced a role that became an owner ([`merge_database_owners`]).
//!
//! An added table qualifies only if it is closed: every column type is a built-in type (no enum,
//! domain, composite or row type, `reg*`, extension type, or array or range of those); defaults,
//! generated columns, CHECK constraints, exclusion constraints and index expressions consist of
//! literals, columns of the table, operators, casts to built-in types and calls of built-in
//! functions (no subquery, parameter, user function, `reg*` cast, or `nextval` of a sequence
//! that was not added with it); foreign keys reference an added table; it is not a partition,
//! an inheritance child or a materialized view and has no non-default operator class, collation
//! or storage reference. Added sequences must not be owned by an existing table.
//!
//! Any other merge also requires that neither side dropped anything (but a database's owner), no object was changed by
//! both, ours did not change role members or default privileges (they decide how theirs' new
//! objects would have been created), and that after the merge every name is still unique in its
//! namespace (relations with indexes, types with row and array types, functions by signature,
//! statistics, casts, triggers and policies). Grants merge per (object, grantee, grantor).
//!
//! The kinds and fields are named exhaustively: [`Catalog`] is destructured below without a
//! `..`, `Type` and `Expr` are matched without a wildcard, so a new catalog field, type or
//! expression does not compile until someone decides whether it may be merged.

use super::{BTreeMap, Catalog, Grant, GrantObject, IndexDef, QualName, SequenceDef, TableDef};
use pgmem_ir::{Expr, FunctionCall, Literal, TypeName};
use pgmem_types::Type;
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

/// Merges the owners of databases per database, into `out` (a copy of the current ones): an entry
/// one side added, changed or removed is taken, one both sides changed differently is a conflict.
fn database_owners(
    base: &BTreeMap<String, String>,
    ours: &BTreeMap<String, String>,
    cur: &BTreeMap<String, String>,
    out: &mut BTreeMap<String, String>,
) -> bool {
    for k in base.keys().chain(ours.keys()) {
        let (b, o, c) = (base.get(k), ours.get(k), cur.get(k));
        if o == b || o == c {
            continue;
        }
        if c != b {
            return false;
        }
        match o {
            Some(o) => out.insert(k.clone(), o.clone()),
            None => out.remove(k),
        };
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

/// `Some(added keys)` if `cur` has every key of `base` unchanged and possibly more; `None` if it
/// dropped or changed one.
fn added_only<K: Ord + Clone, V: Same>(base: &BTreeMap<K, V>, cur: &BTreeMap<K, V>) -> Option<Vec<K>> {
    if base.iter().any(|(k, b)| !cur.get(k).is_some_and(|c| c.same(b))) {
        return None;
    }
    Some(cur.keys().filter(|k| !base.contains_key(*k)).cloned().collect())
}

fn unchanged<K: Ord + Clone, V: Same>(base: &BTreeMap<K, V>, cur: &BTreeMap<K, V>) -> bool {
    added_only(base, cur).is_some_and(|added| added.is_empty())
}

/// Whether a type is built in and refers to no object: not an enum, domain, composite or row
/// type, `reg*` alias or extension type, nor an array or range of one.
fn builtin_type(ty: &Type) -> bool {
    match ty {
        Type::Bool
        | Type::Int2
        | Type::Int4
        | Type::Int8
        | Type::Float4
        | Type::Float8
        | Type::Numeric
        | Type::Text
        | Type::Bytea
        | Type::Uuid
        | Type::Date
        | Type::Time
        | Type::TimeTz
        | Type::Timestamp
        | Type::Timestamptz
        | Type::Interval
        | Type::Jsonb
        | Type::JsonPath
        | Type::TsVector
        | Type::TsQuery
        | Type::Varchar
        | Type::Bpchar
        | Type::Name
        | Type::Char
        | Type::Json
        | Type::Oid
        | Type::Bit
        | Type::VarBit
        | Type::Money
        | Type::Inet
        | Type::Cidr
        | Type::MacAddr
        | Type::MacAddr8 => true,
        Type::Array(t) => builtin_type(t),
        Type::Range(o) | Type::Multirange(o) => pgmem_types::range::entry(*o).is_some(),
        Type::Unknown
        // Names roles.
        | Type::AclItem
        | Type::Tid
        | Type::Xid
        | Type::Cid
        | Type::Reg(_)
        | Type::Void
        | Type::Int2Vector
        | Type::OidVector
        | Type::Enum(_)
        | Type::Domain(_)
        | Type::Composite(_)
        | Type::Record
        | Type::CiText
        | Type::HStore => false,
    }
}

/// What an added object's expressions may refer to.
struct Closed<'a> {
    /// Names of user functions: a call of one is not built in.
    functions: HashSet<&'a str>,
    /// Names of user types, tables and views: a type name that is one is not built in.
    types: HashSet<&'a str>,
    /// Sequences added together with the tables.
    sequences: HashSet<&'a str>,
}

impl Closed<'_> {
    fn type_name(&self, t: &TypeName) -> bool {
        let name = t.name.to_lowercase();
        t.schema.as_deref().is_none_or(|s| s == "pg_catalog") && !name.starts_with("reg") && !self.types.contains(name.as_str())
    }

    /// `nextval('s')` and friends: the sequence must be one added with the tables.
    fn own_sequence(&self, arg: &Expr) -> bool {
        match arg {
            Expr::Cast { expr, .. } => self.own_sequence(expr),
            Expr::Literal(Literal::String(s)) => {
                let last = s.rsplit('.').next().unwrap_or(s).trim_matches('"');
                self.sequences.contains(last)
            }
            _ => false,
        }
    }

    fn call(&self, c: &FunctionCall) -> bool {
        let [name] = c.name.0.as_slice() else { return false };
        let name = name.to_lowercase();
        if self.functions.contains(name.as_str())
            || c.filter.is_some()
            || c.over.is_some()
            || !c.order_by.is_empty()
            || !c.within_group.is_empty()
        {
            return false;
        }
        if matches!(name.as_str(), "nextval" | "currval" | "setval" | "lastval") {
            return c.args.first().is_some_and(|a| self.own_sequence(a));
        }
        c.args.iter().all(|a| self.expr(a))
    }

    fn expr(&self, e: &Expr) -> bool {
        let all = |l: &[Expr]| l.iter().all(|e| self.expr(e));
        match e {
            Expr::Literal(_) | Expr::Column(_) => true,
            Expr::Param(_) | Expr::Default => false,
            Expr::TypedString { ty, .. } => self.type_name(ty),
            Expr::Unary { expr, .. } | Expr::Not(expr) | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => self.expr(expr),
            // A stored user collation's name is qualified.
            Expr::Collate { expr, collation } => collation.0.len() == 1 && self.expr(expr),
            Expr::FieldAccess { expr, .. } => self.expr(expr),
            Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => self.expr(left) && self.expr(right),
            Expr::And(l, r) | Expr::Or(l, r) => self.expr(l) && self.expr(r),
            Expr::AtTimeZone { expr, zone } => self.expr(expr) && self.expr(zone),
            Expr::Between { expr, low, high, .. } => self.expr(expr) && self.expr(low) && self.expr(high),
            Expr::InList { expr, list, .. } => self.expr(expr) && all(list),
            Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::Subquery(_) | Expr::ArraySubquery(_) => false,
            Expr::AnyAll { left, right, .. } => match right {
                pgmem_ir::AnyAllRight::Array(a) => self.expr(left) && self.expr(a),
                pgmem_ir::AnyAllRight::Subquery(_) => false,
            },
            Expr::Like { expr, pattern, escape, .. } | Expr::SimilarTo { expr, pattern, escape, .. } => {
                self.expr(expr) && self.expr(pattern) && escape.as_deref().is_none_or(|e| self.expr(e))
            }
            Expr::Case { operand, whens, else_result } => {
                operand.as_deref().is_none_or(|e| self.expr(e))
                    && whens.iter().all(|(w, t)| self.expr(w) && self.expr(t))
                    && else_result.as_deref().is_none_or(|e| self.expr(e))
            }
            Expr::Cast { expr, ty } => self.type_name(ty) && self.expr(expr),
            Expr::Function(c) => self.call(c),
            Expr::Array(l) | Expr::Row(l) => all(l),
            Expr::Subscript { expr, index } => {
                self.expr(expr)
                    && match index {
                        pgmem_ir::Subscript::Index(i) => self.expr(i),
                        pgmem_ir::Subscript::Slice { lower, upper } => {
                            lower.as_deref().is_none_or(|e| self.expr(e)) && upper.as_deref().is_none_or(|e| self.expr(e))
                        }
                    }
            }
        }
    }

    fn index(&self, i: &IndexDef) -> bool {
        i.opclasses.iter().all(|o| o.shown.is_none())
            && i.exprs.iter().all(|e| self.expr(e))
            && i.key_options.iter().all(|o| o.collation < super::FIRST_USER_OID)
            && i.predicate.as_ref().is_none_or(|e| self.expr(e))
    }

    /// An added table that refers to nothing outside itself (`tables`: the names of all added
    /// tables, which a foreign key may reference).
    fn table(&self, t: &TableDef, schemas: &BTreeMap<String, super::SchemaDef>, tables: &BTreeSet<&QualName>) -> bool {
        use super::ConstraintKind::{Check, Exclude, ForeignKey, PrimaryKey, Unique};
        schemas.contains_key(&t.schema)
            && t.matview.is_none()
            && t.columns.iter().all(|c| {
                builtin_type(&c.ty)
                    && c.collation.is_none()
                    && c.default.as_ref().is_none_or(|e| self.expr(e))
                    && c.generated.as_ref().is_none_or(|e| self.expr(e))
            })
            && t.constraints.iter().all(|c| match &c.kind {
                PrimaryKey { .. } | Unique { .. } => true,
                Check { expr } => self.expr(expr),
                ForeignKey { ref_table, .. } => tables.contains(ref_table),
                Exclude { elements, predicate, .. } => {
                    elements.iter().all(|(e, _)| self.expr(e)) && predicate.as_ref().is_none_or(|e| self.expr(e))
                }
            })
            && t.indexes.iter().all(|i| self.index(i))
    }

    fn sequence(&self, s: &SequenceDef, tables: &BTreeSet<&QualName>) -> bool {
        // `(table in the sequence's schema, column)`
        s.owned_by.as_ref().is_none_or(|(table, _)| tables.contains(&QualName::new(&s.schema, table)))
    }
}

/// Whether theirs (`cur`) only added closed tables and sequences to the base, or changed the
/// owners of databases (which [`Catalog::rebase`] checks).
fn only_closed_additions(base: &Catalog, cur: &Catalog) -> bool {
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
        collations: b_collations,
        event_triggers: b_event_triggers,
        rules: b_rules,
        roles: b_roles,
        db_role_settings: b_db_role_settings,
        database_owners: _,
        owners: b_owners,
        extensions: b_extensions,
        ext_members: b_ext_members,
        comments: b_comments,
        partition_keys: b_partition_keys,
        partition_bounds: b_partition_bounds,
        policies: b_policies,
        row_security: b_row_security,
        index_parents: b_index_parents,
        constraint_parents: b_constraint_parents,
        array_names: b_array_names,
        members: b_members,
        grants: b_grants,
        default_privileges: b_default_privileges,
        inheritance: b_inheritance,
        next_oid: _,
    } = base;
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
        collations: c_collations,
        event_triggers: c_event_triggers,
        rules: c_rules,
        roles: c_roles,
        db_role_settings: c_db_role_settings,
        database_owners: _,
        owners: c_owners,
        extensions: c_extensions,
        ext_members: c_ext_members,
        comments: c_comments,
        partition_keys: c_partition_keys,
        partition_bounds: c_partition_bounds,
        policies: c_policies,
        row_security: c_row_security,
        index_parents: c_index_parents,
        constraint_parents: c_constraint_parents,
        array_names: c_array_names,
        members: c_members,
        grants: c_grants,
        default_privileges: c_default_privileges,
        inheritance: c_inheritance,
        next_oid: _,
    } = cur;

    // Fields that must not have changed at all.
    let untouched = unchanged(b_views, c_views)
        && unchanged(b_types, c_types)
        && unchanged(b_functions, c_functions)
        && unchanged(b_triggers, c_triggers)
        && unchanged(b_statistics, c_statistics)
        && unchanged(b_casts, c_casts)
        && unchanged(b_collations, c_collations)
        && unchanged(b_event_triggers, c_event_triggers)
        && unchanged(b_rules, c_rules)
        && unchanged(b_roles, c_roles)
        && unchanged(b_db_role_settings, c_db_role_settings)
        && unchanged(b_extensions, c_extensions)
        && unchanged(b_ext_members, c_ext_members)
        && unchanged(b_comments, c_comments)
        && unchanged(b_partition_keys, c_partition_keys)
        && unchanged(b_partition_bounds, c_partition_bounds)
        && unchanged(b_policies, c_policies)
        && unchanged(b_row_security, c_row_security)
        && unchanged(b_index_parents, c_index_parents)
        && unchanged(b_constraint_parents, c_constraint_parents)
        && b_members == c_members
        && b_default_privileges == c_default_privileges
        && b_inheritance == c_inheritance;
    if !untouched {
        return false;
    }
    // Schemas: only a session's temporary schema.
    let Some(new_schemas) = added_only(b_schemas, c_schemas) else { return false };
    if !new_schemas.iter().all(|s| s.starts_with("pg_temp_")) {
        return false;
    }
    let (Some(new_tables), Some(new_sequences)) = (added_only(b_tables, c_tables), added_only(b_sequences, c_sequences)) else {
        return false;
    };
    let closed = Closed {
        functions: c_functions.values().map(|f| f.name.as_str()).collect(),
        types: c_types
            .values()
            .map(|t| t.name.as_str())
            .chain(c_tables.keys().map(|k| k.name.as_str()))
            .chain(c_views.keys().map(|k| k.name.as_str()))
            .collect(),
        sequences: new_sequences.iter().map(|k| k.name.as_str()).collect(),
    };
    let table_names: BTreeSet<&QualName> = new_tables.iter().collect();
    let mut new_oids = BTreeSet::new();
    for k in &new_tables {
        let t = &c_tables[k];
        if !closed.table(t, c_schemas, &table_names) {
            return false;
        }
        new_oids.insert(t.oid);
        new_oids.extend(t.indexes.iter().map(|i| i.oid));
    }
    for k in &new_sequences {
        let s = &c_sequences[k];
        if !closed.sequence(s, &table_names) {
            return false;
        }
        new_oids.insert(s.oid);
    }
    // Owners and array type names of the added objects.
    let owners_ok = added_only(b_owners, c_owners).is_some_and(|added| added.iter().all(|o| new_oids.contains(o)));
    let array_names_ok = added_only(b_array_names, c_array_names)
        .is_some_and(|added| added.iter().all(|o| new_tables.iter().any(|k| c_tables[k].oid == *o)));
    // Grants: none removed or changed, new ones only on added tables and sequences.
    let grants_ok = b_grants.iter().all(|g| c_grants.contains(g))
        && c_grants.iter().filter(|g| !b_grants.contains(g)).all(|g| match &g.object {
            GrantObject::Relation(o) | GrantObject::Column(o, _) => new_oids.contains(o),
            GrantObject::Schema(_)
            | GrantObject::Function(_)
            | GrantObject::Database
            | GrantObject::Type(_)
            | GrantObject::Parameter(_) => false,
        });
    owners_ok && array_names_ok && grants_ok
}

/// Whether `side` differs from the base in nothing but the owners of databases. Every other field
/// is compared by [`only_closed_additions`], whose additions all belong to a new schema, table or
/// sequence.
fn only_database_owners(base: &Catalog, side: &Catalog) -> bool {
    base.schemas.len() == side.schemas.len()
        && base.tables.len() == side.tables.len()
        && base.sequences.len() == side.sequences.len()
        && only_closed_additions(base, side)
}

/// Whether one side changed the grants on the session's database and the other its owner, whom
/// such a grant names as the grantor. `is_current` tells the name of the session's database.
fn database_grants_conflict(base: &Catalog, owners: &Catalog, granted: &Catalog, is_current: &dyn Fn(&str) -> bool) -> bool {
    let on_database = |c: &Catalog| -> Vec<Grant> { c.grants.iter().filter(|g| g.object == GrantObject::Database).cloned().collect() };
    changed_owners(base, owners).any(|(database, _)| is_current(database)) && on_database(base) != on_database(granted)
}

/// The databases whose owner `side` changed, with the new one.
fn changed_owners<'a>(base: &'a Catalog, side: &'a Catalog) -> impl Iterator<Item = (&'a str, Option<&'a str>)> {
    let databases: BTreeSet<&str> = base.database_owners.keys().chain(side.database_owners.keys()).map(String::as_str).collect();
    databases.into_iter().map(|d| (d, side.database_owner(d))).filter(|(d, owner)| base.database_owner(d) != *owner)
}

/// Merges `owners`, which changed nothing but the owners of databases, with `rest`, which may have
/// changed anything.
fn merge_database_owners(base: &Catalog, owners: &Catalog, rest: &Catalog, is_current: &dyn Fn(&str) -> bool) -> Option<Catalog> {
    // A role the base does not have is the bootstrap superuser or a predefined one.
    let role_is_gone = |name: &str| base.role(name).is_some_and(|before| rest.role(name).is_none_or(|now| now.oid != before.oid));
    if changed_owners(base, owners).any(|(_, owner)| owner.is_some_and(role_is_gone))
        || database_grants_conflict(base, owners, rest, is_current)
    {
        return None;
    }
    let mut out = rest.clone();
    database_owners(&base.database_owners, &owners.database_owners, &rest.database_owners, &mut out.database_owners).then_some(out)
}

impl Catalog {
    /// This (the transaction's) catalog's changes since `base`, applied to `cur`, provided one of
    /// the two only changed the owners of databases, or `cur` only did that and added closed tables
    /// and sequences (see the module comment); `None` otherwise. `is_current` tells whether a name
    /// is that of the database the catalogs belong to. OIDs come from a counter the catalogs share,
    /// so the new objects of both sides never collide.
    pub fn rebase(&self, base: &Catalog, cur: &Catalog, is_current: &dyn Fn(&str) -> bool) -> Option<Catalog> {
        if only_database_owners(base, cur) {
            return merge_database_owners(base, cur, self, is_current);
        }
        if only_database_owners(base, self) {
            return merge_database_owners(base, self, cur, is_current);
        }
        if !only_closed_additions(base, cur) {
            return None;
        }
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
            collations: b_collations,
            event_triggers: b_event_triggers,
            rules: b_rules,
            roles: b_roles,
            db_role_settings: b_db_role_settings,
            database_owners: b_database_owners,
            owners: b_owners,
            extensions: b_extensions,
            ext_members: b_ext_members,
            comments: b_comments,
            partition_keys: b_partition_keys,
            partition_bounds: b_partition_bounds,
            policies: b_policies,
            row_security: b_row_security,
            index_parents: b_index_parents,
            constraint_parents: b_constraint_parents,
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
            collations: o_collations,
            event_triggers: o_event_triggers,
            rules: o_rules,
            roles: o_roles,
            db_role_settings: o_db_role_settings,
            database_owners: o_database_owners,
            owners: o_owners,
            extensions: o_extensions,
            ext_members: o_ext_members,
            comments: o_comments,
            partition_keys: o_partition_keys,
            partition_bounds: o_partition_bounds,
            policies: o_policies,
            row_security: o_row_security,
            index_parents: o_index_parents,
            constraint_parents: o_constraint_parents,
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
            collations: c_collations,
            event_triggers: c_event_triggers,
            rules: c_rules,
            roles: c_roles,
            db_role_settings: c_db_role_settings,
            database_owners: c_database_owners,
            owners: c_owners,
            extensions: c_extensions,
            ext_members: c_ext_members,
            comments: c_comments,
            partition_keys: c_partition_keys,
            partition_bounds: c_partition_bounds,
            policies: c_policies,
            row_security: c_row_security,
            index_parents: c_index_parents,
            constraint_parents: c_constraint_parents,
            array_names: c_array_names,
            members: _,
            grants: c_grants,
            default_privileges: _,
            inheritance: _,
            next_oid: _,
        } = cur;

        let mut out = cur.clone();
        if !map(b_schemas, o_schemas, c_schemas, &mut out.schemas) {
            return None;
        }
        if !map(b_tables, o_tables, c_tables, &mut out.tables) {
            return None;
        }
        if !map(b_views, o_views, c_views, &mut out.views) {
            return None;
        }
        if !map(b_sequences, o_sequences, c_sequences, &mut out.sequences) {
            return None;
        }
        if !map(b_types, o_types, c_types, &mut out.types) {
            return None;
        }
        if !map(b_functions, o_functions, c_functions, &mut out.functions) {
            return None;
        }
        if !map(b_triggers, o_triggers, c_triggers, &mut out.triggers) {
            return None;
        }
        if !map(b_statistics, o_statistics, c_statistics, &mut out.statistics) {
            return None;
        }
        if !map(b_casts, o_casts, c_casts, &mut out.casts) {
            return None;
        }
        if !map(b_collations, o_collations, c_collations, &mut out.collations) {
            return None;
        }
        if !map(b_event_triggers, o_event_triggers, c_event_triggers, &mut out.event_triggers) {
            return None;
        }
        if !map(b_rules, o_rules, c_rules, &mut out.rules) {
            return None;
        }
        if !map(b_roles, o_roles, c_roles, &mut out.roles) {
            return None;
        }
        if !map(b_db_role_settings, o_db_role_settings, c_db_role_settings, &mut out.db_role_settings) {
            return None;
        }
        if !database_owners(b_database_owners, o_database_owners, c_database_owners, &mut out.database_owners) {
            return None;
        }
        // (An owner's role cannot be gone: ours dropped or renamed none, see above.)
        if database_grants_conflict(base, cur, self, is_current) {
            return None;
        }
        if !map(b_owners, o_owners, c_owners, &mut out.owners) {
            return None;
        }
        if !map(b_extensions, o_extensions, c_extensions, &mut out.extensions) {
            return None;
        }
        if !map(b_ext_members, o_ext_members, c_ext_members, &mut out.ext_members) {
            return None;
        }
        if !map(b_comments, o_comments, c_comments, &mut out.comments) {
            return None;
        }
        if !map(b_partition_keys, o_partition_keys, c_partition_keys, &mut out.partition_keys) {
            return None;
        }
        if !map(b_partition_bounds, o_partition_bounds, c_partition_bounds, &mut out.partition_bounds) {
            return None;
        }
        if !map(b_policies, o_policies, c_policies, &mut out.policies) {
            return None;
        }
        if !map(b_row_security, o_row_security, c_row_security, &mut out.row_security) {
            return None;
        }
        if !map(b_index_parents, o_index_parents, c_index_parents, &mut out.index_parents) {
            return None;
        }
        if !map(b_constraint_parents, o_constraint_parents, c_constraint_parents, &mut out.constraint_parents) {
            return None;
        }
        if !map(b_array_names, o_array_names, c_array_names, &mut out.array_names) {
            return None;
        }

        // Role members and default privileges decide how theirs' new objects would have been
        // created; changing them is a conflict.
        if o_members != b_members || o_default_privileges != b_default_privileges {
            return None;
        }
        if !grants(b_grants, o_grants, c_grants, &mut out.grants) {
            return None;
        }
        if o_inheritance != b_inheritance {
            out.inheritance = o_inheritance.clone();
        }
        out.names_are_unique().then_some(out)
    }

    /// Whether every name is still unique in its namespace: relations (with indexes), types
    /// (with row and array types), functions by signature, statistics, casts, collations,
    /// (event) triggers and policies.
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
        for c in self.collations.values() {
            ok &= seen.insert(format!("collation {}.{}", c.schema, c.name));
        }
        for t in self.event_triggers.values() {
            ok &= seen.insert(format!("event trigger {}", t.name));
        }
        for t in self.triggers.values() {
            ok &= seen.insert(format!("trigger {} {}", t.table, t.name));
        }
        for r in self.rules.values() {
            ok &= seen.insert(format!("rule {} {}", r.table, r.name));
        }
        for p in self.policies.values() {
            ok &= seen.insert(format!("policy {} {}", p.table, p.name));
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::{Catalog, GrantObject};
    use crate::RoleDef;

    fn with_roles() -> Catalog {
        let mut c = Catalog::new();
        for name in ["a", "b"] {
            let oid = c.alloc_oid();
            c.put_role(RoleDef::new(oid, name));
        }
        c.set_database_owner("kept", Some("a"));
        c.set_database_owner("dropped", Some("a"));
        c
    }

    fn changed(base: &Catalog, change: impl FnOnce(&mut Catalog)) -> Catalog {
        let mut c = base.clone();
        change(&mut c);
        c
    }

    /// `ours` rebased onto `theirs` in a session of the database `kept`.
    fn rebase(ours: &Catalog, base: &Catalog, theirs: &Catalog) -> Option<Catalog> {
        ours.rebase(base, theirs, &|name| name == "kept")
    }

    #[test]
    fn database_owners_merge_per_database() {
        let base = with_roles();
        let theirs = changed(&base, |c| {
            c.set_database_owner("dropped", None);
            c.set_database_owner("new", Some("b"));
        });
        let ours = changed(&base, |c| c.set_database_owner("kept", Some("b")));
        let merged = rebase(&ours, &base, &theirs).expect("different databases");
        assert_eq!(["kept", "dropped", "new"].map(|d| merged.database_owner(d)), [Some("b"), None, Some("b")]);
        let ours = changed(&base, |c| c.set_database_owner("dropped", Some("b")));
        assert!(rebase(&ours, &base, &theirs).is_none(), "both changed the owner of one database");
    }

    /// Whichever side commits first, changes that merge with nothing else do with new owners.
    #[test]
    fn any_change_merges_with_new_owners() {
        let base = changed(&with_roles(), |c| {
            let oid = c.alloc_oid();
            c.put_role(RoleDef::new(oid, "unrelated"));
        });
        let owners = changed(&base, |c| c.set_database_owner("new", Some("b")));
        let other = changed(&base, |c| {
            c.drop_role("unrelated");
            c.add_member("a", "b", false);
        });
        for (ours, theirs) in [(&owners, &other), (&other, &owners)] {
            let merged = rebase(ours, &base, theirs).expect("merges");
            assert_eq!(merged.database_owner("new"), Some("b"));
            assert!(merged.role("unrelated").is_none());
            assert_eq!(merged.memberships().len(), 1);
        }
        assert!(rebase(&other, &base, &other).is_none(), "neither side changed only owners");
    }

    #[test]
    fn a_role_made_owner_meanwhile_cannot_go() {
        let base = with_roles();
        let owners = changed(&base, |c| c.set_database_owner("new", Some("b")));
        let dropped = changed(&base, |c| {
            c.drop_role("b");
        });
        let renamed = changed(&base, |c| c.rename_role("b", "c"));
        let replaced = changed(&dropped, |c| {
            let oid = c.alloc_oid();
            c.put_role(RoleDef::new(oid, "b"));
        });
        for gone in [dropped, renamed, replaced] {
            assert!(rebase(&gone, &base, &owners).is_none());
            assert!(rebase(&owners, &base, &gone).is_none());
        }
    }

    #[test]
    fn grants_on_the_database_conflict_with_its_new_owner_only() {
        let base = with_roles();
        let granted = changed(&base, |c| c.grant(GrantObject::Database, "b", "a", &['c'], false));
        for (database, merges) in [("new", true), ("kept", false)] {
            let owners = changed(&base, |c| c.set_database_owner(database, Some("b")));
            assert_eq!(rebase(&granted, &base, &owners).is_some(), merges, "{database}");
            assert_eq!(rebase(&owners, &base, &granted).is_some(), merges, "{database}");
        }
    }
}
