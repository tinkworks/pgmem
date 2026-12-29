//! Merging a transaction's DDL into a catalog other transactions changed since it was copied.
//!
//! A transaction works on a copy of the committed catalog ("ours"). When another transaction
//! commits DDL, that copy is stale against the current catalog ("theirs"), and ours' changes
//! are replayed onto theirs: every object is taken from the side that changed it.
//!
//! At READ COMMITTED this happens before every statement (`Txn::begin_statement`) and once more
//! at COMMIT, so what a statement reads is as new as in PostgreSQL, whose catalog reads always see
//! the latest commit. What may change between a statement and the next replay is what PostgreSQL's
//! locks let change, provided ours holds the relation locks PostgreSQL takes. Where pgmem takes no
//! such lock (roles, and the uses of functions and types that `object_locks.rs` leaves out), the replay itself
//! refuses, with `40001`, except that new objects of one side follow a type or collation that the
//! other renamed or moved ([`Renames`]), as PostgreSQL's do, which hold its OID:
//!
//! - an object both sides changed, except added indexes of one table and a comment (ours is the
//!   later one);
//! - an object one side dropped or renamed that a change of the other mentions, by OID or by name
//!   as a word in one of its strings (stored expressions name what they use). Relation references that are stored as
//!   names (foreign keys, owned sequences) are compared with their schema, and an object's own
//!   name, its columns' names and a function's untracked body are not mentions. Nor is what the query of a
//!   changed view, materialized view or SQL-standard body names, if it is the base's: the other side knew the
//!   query. It conflicts only with a drop of a relation it reads;
//! - a table or view one side changed that the other's changes refer to (an inheritance child, a
//!   view), except, outside of inheritance, for indexes;
//! - a change of a type, or of a relation's columns, with which a stored expression of the other side
//!   is no longer valid, has another enum value or, as a view, other columns (`Txn::refreshed_catalog` has them bound
//!   again). Every other change of a domain, enum or composite type reaches its users, who hold its
//!   OID, as if they had been created after it;
//! - rows stored under another definition of a type (`Txn::refreshed_catalog`);
//! - a merge in which a name is no longer unique in its namespace (the types and functions of installed
//!   extensions count, under the extension's schema), or a type contains itself.
//!
//! Before that, at READ COMMITTED, each side's catalog gets the schema names the other side gave
//! ([`Catalog::follow_schemas`]), so a renamed schema is not a change here. At every level it also gets
//! the names and schemas the other side gave to functions ([`Catalog::follow_functions`]).
//!
//! REPEATABLE READ and SERIALIZABLE transactions keep the catalog of their snapshot until COMMIT, so
//! what their statements read can be long out of date. They commit as if they had run before theirs
//! (`strict`), which needs the two sides to be [`independent`]: besides the rules above, neither changed a
//! relation, type or cast that the other's changes refer to, by OID or by name (added indexes aside, and
//! the new name or schema of a sequence that is referred to by OID), or a type that a type, column or
//! function they refer to is made of, they did not both attach something to one parent, neither changed the
//! triggers of a table the other attached a partition to, the owner of an object the other granted
//! something on, or default privileges for objects like one the other created (unless it only added some),
//! neither took a child or partition from a table that the other changed or refers to with a foreign key,
//! and they did not both change role members or the grants of one object. Everything else is `40001`.
//! Failing too often costs a test a retry; committing a catalog or rows no serial order could produce is
//! worse.
//!
//! Independent of all but changed default privileges is a theirs that only added objects that refer to
//! nothing outside themselves, and nothing else (every other field must be equal to the base):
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
//! replaced a role that became an owner ([`merge_database_owners`]). (A REPEATABLE READ or
//! SERIALIZABLE transaction gets no further than the commits since its snapshot: see above.)
//!
//! An added table qualifies only if it is closed: every column type is a built-in type (no enum,
//! domain, composite or row type, `reg*`, extension type, or array or range of those); defaults,
//! generated columns, CHECK constraints, exclusion constraints and index expressions consist of
//! literals, columns of the table, operators, casts to built-in types and calls of built-in
//! functions (no subquery, parameter, user function, `reg*` cast, or `nextval` of a sequence
//! that was not added with it); foreign keys reference an added table; it is not a partition,
//! an inheritance child, a typed table or a materialized view and has no non-default operator class, collation
//! or storage reference. Added sequences must not be owned by an existing table.
//!
//! The kinds and fields are named exhaustively: [`Catalog`] is destructured below without a
//! `..`, `Type` and `Expr` are matched without a wildcard, so a new catalog field, type or
//! expression does not compile until someone decides whether it may be merged.

use super::{Catalog, ConstraintKind, FunctionDef, Grant, GrantObject, IndexDef, Oid, QualName, SequenceDef, TableDef};
use crate::map::{Map, unlike};
use crate::named::{ArrayNames, Named, Object};
use crate::names::not_in;
use crate::rewrite::Renamed;
use pgmem_ir::{Expr, FunctionCall, Leaf, Literal, TypeName};
use pgmem_types::{RegKind, Type};
use std::collections::{BTreeMap, BTreeSet, HashSet};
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
    Oid,
    Vec<String>,
    (bool, bool)
);

/// The keys whose entries differ between the maps, each once.
fn differing_keys<'a, K: Ord, V: Same>(a: &'a Map<K, V>, b: &'a Map<K, V>) -> BTreeSet<&'a K> {
    unlike(a, b, Same::same).chain(unlike(b, a, Same::same)).map(|(k, _)| k).collect()
}

/// A map of the catalog that a merge changes, with the lookups some keep beside it.
trait Entries<K, V> {
    fn at(&self, key: &K) -> Option<&V>;
    fn put(&mut self, key: &K, value: Option<V>);
}

impl<K: Ord + Clone, V: Clone> Entries<K, V> for Map<K, V> {
    fn at(&self, key: &K) -> Option<&V> {
        self.get(key)
    }

    fn put(&mut self, key: &K, value: Option<V>) {
        match value {
            Some(v) => self.insert(key.clone(), v),
            None => self.remove(key),
        };
    }
}

impl<T: Object> Entries<QualName, Arc<T>> for Named<T> {
    fn at(&self, key: &QualName) -> Option<&Arc<T>> {
        self.get(key)
    }

    fn put(&mut self, key: &QualName, value: Option<Arc<T>>) {
        match value {
            Some(v) => self.insert(key.clone(), v),
            None => self.remove(key),
        };
    }
}

impl Entries<Oid, String> for ArrayNames {
    fn at(&self, key: &Oid) -> Option<&String> {
        self.get(key)
    }

    fn put(&mut self, key: &Oid, value: Option<String>) {
        match value {
            Some(v) => self.insert(*key, v),
            None => self.remove(key),
        };
    }
}

fn same<V: Same>(a: Option<&V>, b: Option<&V>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same(b),
        (None, None) => true,
        _ => false,
    }
}

/// Replays `ours`' changes against `base` onto `out` (a copy of the current catalog's map): an
/// entry one side added, changed or removed is taken. `both` merges one that both changed
/// differently, given the base's, ours and theirs. False if it cannot.
fn map<K: Ord, V: Same + Clone>(
    base: &Map<K, V>,
    ours: &Map<K, V>,
    out: &mut impl Entries<K, V>,
    both: impl Fn(Option<&V>, &V, &V) -> Option<V>,
) -> bool {
    for k in differing_keys(base, ours) {
        let (b, o, c) = (base.get(k), ours.get(k), out.at(k));
        if same(o, c) {
            continue;
        }
        let merged = if same(c, b) {
            o.cloned()
        } else {
            let (Some(o), Some(c)) = (o, c) else { return false };
            let Some(merged) = both(b, o, c) else { return false };
            Some(merged)
        };
        out.put(k, merged);
    }
    true
}

/// One side changed only what the function's definition names, as the rename of an attribute it reads does, the other
/// something else. (Two changes of the function itself don't get here: the second waits for the first, and fails.)
fn both_renamed(base: Option<&Arc<FunctionDef>>, ours: &Arc<FunctionDef>, theirs: &Arc<FunctionDef>) -> Option<Arc<FunctionDef>> {
    let base = base?;
    let with_code = |f: &FunctionDef, of: &FunctionDef| FunctionDef { sql_body: of.sql_body.clone(), args: of.args.clone(), ..f.clone() };
    let same_code = |f: &FunctionDef| f.sql_body == base.sql_body && f.args == base.args;
    let only_code = |f: &FunctionDef| with_code(f, base) == **base;
    match (same_code(ours), same_code(theirs)) {
        (true, false) if only_code(theirs) => Some(Arc::new(with_code(ours, theirs))),
        (false, true) if only_code(ours) => Some(Arc::new(with_code(theirs, ours))),
        _ => None,
    }
}

fn never<V>(_: Option<&V>, _: &V, _: &V) -> Option<V> {
    None
}

/// Two transactions may create indexes on one table at a time (SHARE does not conflict with
/// itself). Every other change of a table conflicts with itself in Postgres' lock table.
fn both_indexed(base: Option<&Arc<TableDef>>, ours: &Arc<TableDef>, theirs: &Arc<TableDef>) -> Option<Arc<TableDef>> {
    let base = base?;
    let only_added = |side: &TableDef| only_indexes_differ(base, side) && base.indexes.iter().all(|i| side.indexes.contains(i));
    if !only_added(ours) || !only_added(theirs) {
        return None;
    }
    let mut merged = (**theirs).clone();
    merged.indexes.extend(ours.indexes.iter().filter(|i| !base.indexes.contains(i)).cloned());
    Some(Arc::new(merged))
}

/// Whether the columns of `old` are in `new` with their names and types.
fn keeps_columns(old: &TableDef, new: &TableDef) -> bool {
    let shape = |c: &super::ColumnDef| (c.name.clone(), c.ty.clone(), c.typmod, c.dropped, c.collation);
    old.columns.len() <= new.columns.len() && old.columns.iter().zip(&new.columns).all(|(a, b)| shape(a) == shape(b))
}

fn only_indexes_differ(a: &TableDef, b: &TableDef) -> bool {
    let mut b = b.clone();
    b.indexes.clone_from(&a.indexes);
    *a == b
}

/// Merges a list per key: an entry one side added, changed or removed is taken, one both sides
/// changed differently is a conflict.
fn list<T: PartialEq + Clone>(base: &[T], ours: &[T], out: &mut Vec<T>, same_key: impl Fn(&T, &T) -> bool) -> bool {
    if base == ours {
        return true;
    }
    if base == out.as_slice() {
        *out = ours.to_vec();
        return true;
    }
    let cur = std::mem::take(out);
    let mut keys: Vec<&T> = Vec::new();
    for e in cur.iter().chain(ours).chain(base) {
        if !keys.iter().any(|k| same_key(k, e)) {
            keys.push(e);
        }
    }
    let mut merged = Vec::new();
    for k in keys {
        let get = |l: &[T]| l.iter().find(|e| same_key(e, k)).cloned();
        let (b, o, c) = (get(base), get(ours), get(&cur));
        let pick = if o == b || o == c {
            c
        } else if c == b {
            o
        } else {
            return false;
        };
        merged.extend(pick);
    }
    *out = merged;
    true
}

/// Merges the owners of databases per database, into `out` (a copy of the current ones): an entry
/// one side added, changed or removed is taken, one both sides changed differently is a conflict.
fn database_owners(
    base: &Map<String, String>,
    ours: &Map<String, String>,
    cur: &Map<String, String>,
    out: &mut Map<String, String>,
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

/// `Some(added keys)` if `cur` has every key of `base` unchanged and possibly more; `None` if it
/// dropped or changed one.
fn added_only<K: Ord + Clone, V: Same>(base: &Map<K, V>, cur: &Map<K, V>) -> Option<Vec<K>> {
    if unlike(base, cur, Same::same).next().is_some() {
        return None;
    }
    Some(unlike(cur, base, Same::same).map(|(k, _)| k.clone()).collect())
}

fn unchanged<K: Ord + Clone, V: Same>(base: &Map<K, V>, cur: &Map<K, V>) -> bool {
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

/// The functions pgmem implements for extensions, recorded from PostgreSQL 18 (one tab-separated
/// row each; `pgmem-exec` reads the full row, the merge only the extension, name and argument
/// types).
pub const EXTENSION_PROCS: &str = include_str!("pg_extension_procs.tsv");

/// The OID of the first function in [`EXTENSION_PROCS`]; each row has the next one. A user function
/// with such an OID is the extension's own, redefined by `CREATE OR REPLACE FUNCTION`.
pub const EXTENSION_PROC_OID_BASE: Oid = 90_200;

/// The types extensions provide, as (extension, `pg_type.typname`); their array types are
/// `_typname`.
pub const EXTENSION_TYPE_NAMES: &[(&str, &str)] = &[("citext", "citext"), ("hstore", "hstore")];

/// The types and functions of the extensions installed in `cat`: (schema, type name) with the
/// array type names, and (schema, name, argument types) for the functions.
struct ExtensionObjects {
    types: Vec<(String, String)>,
    functions: Vec<(String, String, Vec<Type>)>,
}

/// The names of the types extension `ext` provides, array types included.
pub(crate) fn extension_type_names(ext: &str) -> impl Iterator<Item = String> {
    EXTENSION_TYPE_NAMES.iter().filter(move |(e, _)| *e == ext).flat_map(|(_, n)| [(*n).to_owned(), format!("_{n}")])
}

/// The functions extension `ext` provides: OID, name, and argument type OIDs separated by spaces.
pub(crate) fn extension_functions(ext: &str) -> impl Iterator<Item = (Oid, &'static str, &'static str)> {
    EXTENSION_PROCS.lines().zip(EXTENSION_PROC_OID_BASE..).filter_map(move |(line, oid)| {
        let mut f = line.split('\t');
        (f.next()? == ext).then_some(())?;
        Some((oid, f.next()?, f.nth(10)?))
    })
}

/// The names of the types and functions extension `ext` provides, as stored expressions call them.
fn extension_names(ext: &str) -> impl Iterator<Item = String> {
    extension_type_names(ext).chain(extension_functions(ext).map(|(_, name, _)| name.to_owned()))
}

/// How [`Refs`] shows a column, argument or domain of a type of extension `ext`: the type itself,
/// which follows the extension to another schema but does not outlive it.
fn extension_type_refs(ext: &str) -> impl Iterator<Item = String> {
    let types = EXTENSION_TYPE_NAMES.iter().filter(move |(e, _)| *e == ext);
    types.filter_map(|(_, n)| Type::from_sql_name(n)).map(|t| format!("{t:?}"))
}

fn extension_objects(cat: &Catalog) -> ExtensionObjects {
    let mut out = ExtensionObjects { types: Vec::new(), functions: Vec::new() };
    for e in cat.extensions.values() {
        out.types.extend(extension_type_names(&e.name).map(|n| (e.schema.clone(), n)));
        for (oid, name, args) in extension_functions(&e.name) {
            // Redefined: it is among the catalog's own functions.
            if cat.functions.contains_key(&oid) {
                continue;
            }
            let args = args.split(' ').filter_map(|o| o.parse().ok()).map(|o| Type::from_oid(o).unwrap_or(Type::Unknown));
            out.functions.push((e.schema.clone(), name.to_owned(), args.collect()));
        }
    }
    // Arguments with no `Type` (`internal`, `cstring`) collapse to one; the extension does not
    // collide with itself.
    out.functions.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    out.functions.dedup();
    out
}

/// What an added object's expressions may refer to.
struct Closed<'a> {
    /// Names of user functions: a call of one is not built in.
    functions: HashSet<&'a str>,
    /// Names of user types, tables and views: a type name that is one is not built in.
    types: HashSet<&'a str>,
    /// The OIDs of sequences added together with the tables.
    sequences: HashSet<Oid>,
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
            Expr::Literal(Literal::String(s)) => s.parse().is_ok_and(|oid| self.sequences.contains(&oid)),
            _ => false,
        }
    }

    fn call(&self, c: &FunctionCall) -> bool {
        let [name] = c.name.0.as_slice() else { return false };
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
            Expr::Subscript { expr, index, .. } => {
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
    fn table(&self, t: &TableDef, schemas: &Map<String, super::SchemaDef>, tables: &BTreeSet<&QualName>) -> bool {
        use super::ConstraintKind::{Check, Exclude, ForeignKey, PrimaryKey, Unique};
        schemas.contains_key(&t.schema)
            && t.matview.is_none()
            && t.of_type.is_none()
            && t.columns.iter().all(|c| {
                builtin_type(&c.ty)
                    && c.collation.is_none()
                    && c.default.iter().chain(&c.own_default).all(|e| self.expr(e))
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
        names_in_flight: _,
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
        names_in_flight: _,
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
    // The types and functions of the installed extensions (the base's too) are not built in.
    let extension_objects = extension_objects(cur);
    let closed = Closed {
        functions: c_functions
            .values()
            .map(|f| f.name.as_str())
            .chain(extension_objects.functions.iter().map(|(_, n, _)| n.as_str()))
            .collect(),
        types: c_types
            .values()
            .map(|t| t.name.as_str())
            .chain(c_tables.keys().map(|k| k.name.as_str()))
            .chain(c_views.keys().map(|k| k.name.as_str()))
            .chain(extension_objects.types.iter().map(|(_, n)| n.as_str()))
            .collect(),
        sequences: new_sequences.iter().map(|k| c_sequences[k].oid).collect(),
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
    let grants_ok = not_in(b_grants, c_grants).is_empty()
        && not_in(c_grants, b_grants).into_iter().all(|g| match &g.object {
            GrantObject::Relation(o) | GrantObject::Column(o, _) => new_oids.contains(o),
            GrantObject::Schema(_)
            | GrantObject::Function(_)
            | GrantObject::Database
            | GrantObject::Type(_)
            | GrantObject::Parameter(_) => false,
        });
    owners_ok && array_names_ok && grants_ok
}

/// `ALTER SCHEMA ... RENAME` on a catalog: the old name and the new one.
pub type SchemaRename = fn(&mut Catalog, &str, &str) -> pgmem_types::SqlResult<()>;

/// `ALTER FUNCTION ... RENAME` and `SET SCHEMA` on a catalog: the functions and their new names.
pub type FunctionRename = fn(&mut Catalog, &[(Oid, QualName)]);

/// What a side changed that the other's changes may have been made for as it was.
#[derive(Default)]
struct Touched {
    /// Relations and types, with the row types of relations.
    oids: BTreeSet<Oid>,
    names: BTreeSet<String>,
    /// The types of extensions, which have no quotes in the text ([`extension_type_refs`]).
    variants: BTreeSet<String>,
    relations: BTreeSet<QualName>,
    /// Objects a grant or an owner may be out of date for: relations whose columns changed (a grant
    /// on a column names it), and all with another owner (a first grant writes down the owner's).
    acl: BTreeSet<Oid>,
    /// Schemas with another owner.
    schemas: BTreeSet<String>,
    /// Tables whose triggers changed: new partitions get copies.
    triggers: BTreeSet<Oid>,
    /// Partitions that were detached or got another bound.
    detached: BTreeSet<Oid>,
    /// The partitioned tables above them: rows a new foreign key refers to may be gone.
    shrunk: BTreeSet<QualName>,
}

impl Touched {
    fn between(base: &Catalog, side: &Catalog) -> Touched {
        let mut out = Touched::default();
        // Types and row types whose values or fields are others now.
        let mut types = BTreeSet::new();
        for (b, now) in replaced(&base.tables, &side.tables) {
            let adds_indexes = |n: &TableDef| only_indexes_differ(b, n) && b.indexes.iter().all(|i| n.indexes.contains(i));
            if now.is_some_and(|n| adds_indexes(n)) {
                continue;
            }
            out.relation(b.oid, b.qualified());
            if now.is_none_or(|n| n.columns != b.columns) {
                out.acl.insert(b.oid);
                types.insert(super::rowtype_oid(b.oid));
            }
        }
        for (b, _) in replaced(&base.views, &side.views) {
            types.insert(super::rowtype_oid(b.oid));
            out.relation(b.oid, QualName::new(&b.schema, &b.name));
            out.acl.insert(b.oid);
        }
        for (b, _) in replaced(&base.sequences, &side.sequences) {
            let name = QualName::new(&b.schema, &b.name);
            let named = |s: &SequenceDef| SequenceDef { schema: b.schema.clone(), name: b.name.clone(), ..s.clone() };
            if side.sequences.values().any(|s| s.oid == b.oid && named(s) == **b) {
                // Expressions hold its OID, so only what names it notices another name or schema.
                out.names.insert(b.name.clone());
                out.relations.insert(name);
            } else {
                out.relation(b.oid, name);
            }
        }
        for (b, now) in replaced(&base.types, &side.types) {
            out.oids.insert(b.oid);
            out.names.insert(b.name.clone());
            // What uses an enum through something else does not notice a new label.
            if now.is_none_or(|n| n.oid != b.oid || !same_or_grown(&b.kind, &n.kind)) {
                types.insert(b.oid);
            }
        }
        out.built_over(base, types);
        // Its new members move and go along with an extension.
        for (b, _) in replaced(&base.extensions, &side.extensions) {
            out.oids.insert(b.oid);
            out.names.insert(b.name.clone());
            out.names.extend(extension_names(&b.name));
            out.variants.extend(extension_type_refs(&b.name));
        }
        out.owners(base, side);
        let triggers = changed(&base.triggers, &side.triggers).chain(changed(&side.triggers, &base.triggers));
        out.triggers.extend(triggers.map(|(_, t)| t.table));
        out.detached.extend(changed(&side.partition_bounds, &base.partition_bounds).map(|(oid, _)| *oid));
        let above = out.detached.iter().flat_map(|oid| base.partition_ancestors(*oid));
        out.shrunk = above.filter_map(|oid| base.table_by_oid(oid)).map(|t| t.qualified()).collect();
        out
    }

    /// Counts what the base builds over `types`, directly or not, as changed too: other types, relations
    /// with such a column and functions with such an argument or result. Who uses one of these need not
    /// mention the type itself.
    fn built_over(&mut self, base: &Catalog, mut types: BTreeSet<Oid>) {
        if types.is_empty() {
            return;
        }
        enum User {
            Type(Oid, String),
            Relation(Oid, QualName),
            Function(Oid, String),
        }
        let defs = base.types.values().map(|t| (format!("{:?}", t.kind), User::Type(t.oid, t.name.clone())));
        let tables = base.tables.values().map(|t| {
            let columns: Vec<_> = t.live_columns().map(|(_, c)| &c.ty).collect();
            (format!("{columns:?}"), User::Relation(t.oid, t.qualified()))
        });
        let views = base.views.values().map(|v| {
            let name = QualName::new(&v.schema, &v.name);
            (format!("{:?}", v.column_types), User::Relation(v.oid, name))
        });
        let functions = base.functions.values().map(|f| {
            let args: Vec<_> = f.args.iter().map(|a| &a.ty).collect();
            (format!("{args:?} {:?}", f.ret), User::Function(f.oid, f.name.clone()))
        });
        let mut rest: Vec<(String, User)> = defs.chain(tables).chain(views).chain(functions).collect();
        while !types.is_empty() {
            let (users, others): (Vec<_>, Vec<_>) =
                rest.into_iter().partition(|(shown, _)| types.iter().any(|o| mentions(shown, &o.to_string())));
            rest = others;
            types.clear();
            for (_, user) in users {
                match user {
                    User::Type(oid, name) => {
                        types.insert(oid);
                        self.oids.insert(oid);
                        self.names.insert(name);
                    }
                    User::Relation(oid, name) => {
                        types.insert(super::rowtype_oid(oid));
                        self.relation(oid, name);
                    }
                    User::Function(oid, name) => {
                        self.oids.insert(oid);
                        self.names.insert(name);
                    }
                }
            }
        }
    }

    /// Existing objects with another owner. A relation counts as changed itself: its owner is that of
    /// the sequences its new columns own.
    fn owners(&mut self, base: &Catalog, side: &Catalog) {
        let owned = changed(&base.owners, &side.owners).chain(changed(&side.owners, &base.owners));
        for oid in owned.map(|(oid, _)| *oid).collect::<BTreeSet<_>>() {
            self.acl.insert(oid);
            if let Some(r) = base.relation_by_oid(oid) {
                self.relation(oid, QualName::new(r.schema(), r.name()));
            }
        }
        for (b, now) in replaced(&base.schemas, &side.schemas) {
            if now.is_none_or(|n| n.owner != b.owner) {
                self.schemas.insert(b.name.clone());
            }
        }
    }

    fn relation(&mut self, oid: Oid, name: QualName) {
        self.oids.extend([oid, super::rowtype_oid(oid)]);
        self.names.insert(name.name.clone());
        self.relations.insert(name);
    }

    fn used_by(&self, refs: &Refs) -> bool {
        let shown = |text: &str, oids: &BTreeSet<Oid>| oids.iter().any(|o| mentions(text, &o.to_string()));
        let named = |text: &str, names: &BTreeSet<String>| {
            let text = quoted(text);
            names.iter().any(|n| mentions(&text, n))
        };
        !self.relations.is_disjoint(&refs.relations)
            || !self.oids.is_disjoint(&refs.rule_uses)
            || !self.oids.is_disjoint(&refs.attached)
            || !self.detached.is_disjoint(&refs.attached)
            || !self.shrunk.is_disjoint(&refs.relations)
            || !self.oids.is_disjoint(&refs.left)
            || !self.triggers.is_disjoint(&refs.left)
            || shown(&refs.text, &self.oids)
            || shown(&refs.parents, &self.oids)
            || shown(&refs.parents, &self.triggers)
            || shown(&refs.acl, &self.acl)
            || named(&refs.acl, &self.schemas)
            || named(&refs.text, &self.names)
            || self.variants.iter().any(|v| mentions(&refs.text, v))
    }
}

/// Whether ours, made on the catalog `base`, can commit as if it had run before theirs (`cur`): no
/// side changed what the other's changes were made for. What [`Gone::breaks`] and the merge itself
/// refuse is not repeated here.
fn independent(base: &Catalog, ours: &Catalog, cur: &Catalog) -> bool {
    let (our_refs, their_refs) = (Refs::between(base, ours), Refs::between(base, cur));
    // Two partitions, say, whose bounds overlap, or two indexes that make their parent valid.
    let one_parent = !our_refs.parents.is_empty()
        && !their_refs.parents.is_empty()
        && base.tables.values().flat_map(|t| t.indexes.iter().map(|i| i.oid).chain([t.oid])).any(|oid| {
            let oid = oid.to_string();
            mentions(&our_refs.parents, &oid) && mentions(&their_refs.parents, &oid)
        });
    // Two grants can make a circle.
    let both_members = base.members != ours.members && base.members != cur.members;
    // The first change of an object's grants writes down its owner's, which the other may have revoked.
    let granted = |side: &Catalog| -> Vec<GrantObject> {
        let changes = not_in(&side.grants, &base.grants).into_iter().chain(not_in(&base.grants, &side.grants));
        // Revoking a privilege on a table revokes it on the columns.
        let whole = |o: &GrantObject| if let GrantObject::Column(t, _) = o { GrantObject::Relation(*t) } else { o.clone() };
        changes.map(|g| whole(&g.object)).collect()
    };
    let theirs = granted(cur);
    let both_grants = granted(ours).iter().any(|o| theirs.contains(o));
    // Nothing records which cast an expression uses.
    let lost_cast = |side: &Catalog| replaced(&base.casts, &side.casts).next().is_some();
    !one_parent
        && !both_members
        && !both_grants
        && !lost_cast(ours)
        && !lost_cast(cur)
        && !Touched::between(base, cur).used_by(&our_refs)
        && !Touched::between(base, ours).used_by(&their_refs)
}

/// The new objects of `side` that default privileges apply to: their kind (as in
/// [`super::DefaultPrivilege`]) and schema.
fn created<'a>(base: &'a Catalog, side: &'a Catalog) -> BTreeSet<(char, Option<&'a str>)> {
    // By OID: a renamed or moved object is not new.
    let mut out = BTreeSet::new();
    let before: BTreeSet<Oid> = base.tables.values().map(|t| t.oid).chain(base.views.values().map(|v| v.oid)).collect();
    let relations = changed(&base.tables, &side.tables).map(|(_, t)| (t.oid, t.schema.as_str()));
    let relations = relations.chain(changed(&base.views, &side.views).map(|(_, v)| (v.oid, v.schema.as_str())));
    out.extend(relations.filter(|(oid, _)| !before.contains(oid)).map(|(_, s)| ('r', Some(s))));
    let before: BTreeSet<Oid> = base.sequences.values().map(|s| s.oid).collect();
    let sequences = changed(&base.sequences, &side.sequences).filter(|(_, s)| !before.contains(&s.oid));
    out.extend(sequences.map(|(_, s)| ('S', Some(s.schema.as_str()))));
    let before: BTreeSet<Oid> = base.functions.values().map(|f| f.oid).collect();
    let functions = changed(&base.functions, &side.functions).filter(|(_, f)| !before.contains(&f.oid));
    out.extend(functions.map(|(_, f)| ('f', Some(f.schema.as_str()))));
    let before: BTreeSet<Oid> = base.types.values().map(|t| t.oid).collect();
    let types = changed(&base.types, &side.types).filter(|(_, t)| !before.contains(&t.oid));
    out.extend(types.map(|(_, t)| ('T', Some(t.schema.as_str()))));
    // No entry of a schema applies to schemas.
    out.extend(side.schemas.keys().any(|k| !base.schemas.contains_key(k)).then_some(('n', None)));
    out
}

/// The default privileges `side` changed: kind and schema, what it took away and what it added.
struct DefaultChange<'a> {
    kind: char,
    schema: Option<&'a str>,
    lost: bool,
    /// Who got a privilege.
    gained: Vec<String>,
}

impl DefaultChange<'_> {
    fn applies(&self, created: &BTreeSet<(char, Option<&str>)>) -> bool {
        created.iter().any(|(kind, schema)| *kind == self.kind && (self.schema.is_none() || self.schema == *schema))
    }
}

/// Whether `items` give `grantee` the privilege `p`, with the grant option if `grantable`.
fn gives(items: &[super::DefaultItem], grantee: &str, p: char, grantable: bool) -> bool {
    items.iter().any(|i| i.grantee == grantee && if grantable { &i.grantable } else { &i.privileges }.contains(&p))
}

/// The grantees of `items` with something that `other` does not give them.
fn more(items: &[super::DefaultItem], other: &[super::DefaultItem]) -> Vec<String> {
    let missing = |i: &super::DefaultItem| {
        i.privileges.iter().any(|p| !gives(other, &i.grantee, *p, false)) || i.grantable.iter().any(|p| !gives(other, &i.grantee, *p, true))
    };
    items.iter().filter(|i| missing(i)).map(|i| i.grantee.clone()).collect()
}

fn default_changes<'a>(base: &'a Catalog, side: &'a Catalog) -> Vec<DefaultChange<'a>> {
    // A missing entry stands for the hard-wired privileges.
    let items = |c: &Catalog, d: &super::DefaultPrivilege| {
        let entry = c.default_privilege(&d.role, d.schema.as_deref(), d.kind).cloned();
        entry.unwrap_or_else(|| super::DefaultPrivilege::new(&d.role, d.schema.as_deref(), d.kind)).items
    };
    let new = not_in(&side.default_privileges, &base.default_privileges);
    let gone = not_in(&base.default_privileges, &side.default_privileges);
    let change = |d: &'a super::DefaultPrivilege| {
        let (before, now) = (items(base, d), items(side, d));
        DefaultChange { kind: d.kind, schema: d.schema.as_deref(), lost: !more(&before, &now).is_empty(), gained: more(&now, &before) }
    };
    new.into_iter().chain(gone).map(change).collect()
}

/// Whether default privileges that one side changed apply to an object the other created, which has
/// those of the base, and no serial order gives that. Any role's entry counts: the object may have had
/// another owner when it was created.
///
/// - Privileges taken away: `DROP OWNED` also revokes them from the objects it sees.
/// - Privileges added are fine: the object was there first. Not if the side that added them also
///   granted something on existing objects to the same role (`GRANT ... ON ALL TABLES` misses the new
///   one), or if each side added some that apply to an object of the other.
fn stale_defaults(base: &Catalog, ours: &Catalog, cur: &Catalog) -> bool {
    if base.default_privileges == ours.default_privileges && base.default_privileges == cur.default_privileges {
        return false;
    }
    let applying = |entries: &Catalog, objects: &Catalog| -> (bool, bool) {
        let created = created(base, objects);
        let changes = default_changes(base, entries);
        let mut applying = changes.iter().filter(|c| c.applies(&created)).peekable();
        let any = applying.peek().is_some();
        let grants = not_in(&entries.grants, &base.grants);
        let granted = |to: &str| grants.iter().any(|g| g.grantee == to && base.has_object(&g.object));
        (any, applying.any(|c| c.lost || c.gained.iter().any(|to| granted(to))))
    };
    let ((our_any, our_stale), (their_any, their_stale)) = (applying(ours, cur), applying(cur, ours));
    our_stale || their_stale || (our_any && their_any)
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

/// What one side's changes took away or altered under objects the other side may refer to.
#[derive(Default)]
struct Gone {
    /// Dropped objects.
    oids: BTreeSet<Oid>,
    /// Old names of dropped and renamed objects.
    names: BTreeSet<String>,
    /// The types of extensions, which have no quotes in the text ([`extension_type_refs`]).
    variants: BTreeSet<String>,
    /// Old names of dropped, renamed and moved relations.
    relations: BTreeSet<QualName>,
    schemas: BTreeSet<String>,
    /// Tables and views with another definition (columns, constraints).
    changed: BTreeSet<Oid>,
    changed_relations: BTreeSet<QualName>,
    /// Those of `changed` that dropped, renamed or retyped a column.
    reshaped: BTreeSet<Oid>,
    /// Tables with other indexes.
    indexed: BTreeSet<Oid>,
}

/// What one side's new and changed objects refer to, as text to look for OIDs and names in.
#[derive(Default)]
struct Refs {
    /// Definitions, without the objects' own names.
    text: String,
    /// Those of `text` that hold expressions: all but the types of columns, attributes, arguments and
    /// results.
    exprs: String,
    /// Owners, grants, memberships and settings: they name objects and roles.
    acl: String,
    /// Inheritance and partitioning.
    parents: String,
    /// The tables of indexes attached to a parent, and of the indexes above.
    attached: BTreeSet<Oid>,
    /// Children and partitions that lost a parent, and those parents: a change of the parent went to
    /// the child as well. Only [`independent`] asks: locks keep the two apart at READ COMMITTED.
    left: BTreeSet<Oid>,
    /// Relations referred to by a stored name.
    relations: BTreeSet<QualName>,
    /// Schemas that new objects are in.
    schemas: BTreeSet<String>,
    /// Relations and functions that rules use. New constraints, columns and column settings of
    /// theirs do not break a rule.
    rule_uses: BTreeSet<Oid>,
    /// The relations in the queries of changed views, materialized views and SQL-standard bodies that are the
    /// base's: whatever the other side did, it did knowing the query. The query holds OIDs,
    /// so it does not notice another name or schema either.
    kept: BTreeSet<Oid>,
}

/// Adds the relation a leaf of a stored query or statement names, which it does by OID.
fn stored_relation(leaf: Leaf, out: &mut BTreeSet<Oid>) {
    if let Leaf::Relation(name) | Leaf::Target(name) = leaf {
        out.extend(name.relation_oid());
    }
}

/// The types and collations one side gave another name or schema. (The multirange type of a range type
/// keeps its name.) Not the row types of relations, whose names are locked with them.
#[derive(Default)]
struct Renames {
    /// By OID: the old name, the new one and that of the array type.
    types: Vec<(Oid, Renamed, Option<String>)>,
    collations: Vec<(Oid, Renamed)>,
    /// The types it dropped, whose names others may have now.
    dropped: BTreeMap<QualName, Oid>,
}

impl Renames {
    fn between(base: &Catalog, side: &Catalog) -> Renames {
        let mut out = Renames::default();
        // A schema that was renamed or dropped with its objects: `Gone` finds what uses it.
        let kept = |schema: &str| side.schemas.contains_key(schema);
        for (b, now) in replaced(&base.types, &side.types) {
            if now.is_some_and(|n| n.oid == b.oid) || !kept(&b.schema) {
                continue;
            }
            if let Some(n) = side.types.values().find(|t| t.oid == b.oid) {
                let names = (QualName::new(&b.schema, &b.name), QualName::new(&n.schema, &n.name));
                out.types.push((b.oid, names, side.array_names.get(&b.oid).cloned()));
            } else {
                out.dropped.insert(QualName::new(&b.schema, &b.name), b.oid);
            }
        }
        for (b, now) in replaced(&base.collations, &side.collations) {
            if let Some(n) = now.filter(|n| kept(&b.schema) && (&n.schema, &n.name) != (&b.schema, &b.name)) {
                out.collations.push((b.oid, (QualName::new(&b.schema, &b.name), QualName::new(&n.schema, &n.name))));
            }
        }
        out
    }

    fn is_empty(&self) -> bool {
        self.types.is_empty() && self.collations.is_empty()
    }

    fn names(&self) -> impl Iterator<Item = &Renamed> {
        self.types.iter().map(|(_, renamed, _)| renamed).chain(self.collations.iter().map(|(_, renamed)| renamed))
    }

    /// Whether the objects went to a schema of the base that `other` no longer has.
    fn schema_is_gone(&self, base: &Catalog, other: &Catalog) -> bool {
        self.names().any(|(_, new)| {
            base.schemas.get(&new.schema).is_some_and(|b| other.schemas.get(&new.schema).is_none_or(|now| now.oid != b.oid))
        })
    }

    /// Whether an old name is left in `refs`, of a side that has the new names, where it may be the text
    /// of a `regtype` or `regcollation`: those are not followed.
    fn in_text(&self, refs: &Refs) -> bool {
        let reg = refs.text.contains("Reg(") || refs.exprs.contains("\"regtype\"") || refs.exprs.contains("\"regcollation\"");
        let names = if reg { quoted(&refs.exprs) } else { String::new() };
        reg && self.names().any(|(old, _)| mentions(&names, &old.name))
    }

    /// `to` with the new names, or None if it has another object of such a name, or one of these
    /// under a name of its own.
    fn applied(&self, to: &Catalog) -> Option<Catalog> {
        let mut out = to.clone();
        // All of them leave before the first arrives: names may be swapped.
        let mut moved = Vec::new();
        for (oid, (old, new), array) in &self.types {
            let mut def = out.types.remove(old).filter(|t| t.oid == *oid)?;
            let t = Arc::make_mut(&mut def);
            (t.schema, t.name) = (new.schema.clone(), new.name.clone());
            moved.push((new.clone(), def));
            if let Some(array) = array {
                out.array_names.insert(*oid, array.clone());
            }
        }
        for (name, def) in moved {
            if let Some(holder) = out.types.insert(name.clone(), def) {
                if self.dropped.get(&name) != Some(&holder.oid) {
                    return None;
                }
                // It goes with the merge. Until then it keeps its definition, under a key no type has.
                out.types.insert(QualName::new("", &holder.oid.to_string()), holder);
            }
        }
        for (oid, (old, new)) in &self.collations {
            let def = Arc::make_mut(out.collations.get_mut(oid)?);
            if (&def.schema, &def.name) != (&old.schema, &old.name) {
                return None;
            }
            (def.schema, def.name) = (new.schema.clone(), new.name.clone());
        }
        let names = |(_, renamed, _): &(Oid, Renamed, Option<String>)| renamed.clone();
        out.rewrite_type_refs(&self.types.iter().map(names).collect::<Vec<_>>());
        out.rewrite_collation_refs(&self.collations.iter().map(|(_, renamed)| renamed.clone()).collect::<Vec<_>>());
        Some(out)
    }
}

/// Whether `text` (`{:?}` output) has `word` as a word of its own.
fn mentions(text: &str, word: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let find = |needle: &str| {
        text.match_indices(needle).any(|(at, _)| {
            let before = text[..at].chars().next_back().is_some_and(ident) && needle.starts_with(ident);
            let after = text[at + needle.len()..].chars().next().is_some_and(ident) && needle.ends_with(ident);
            !before && !after
        })
    };
    // As the text shows it: escaped, and inside SQL text with its quotes doubled.
    let shown = |s: &str| {
        let s = format!("{s:?}");
        s[1..s.len() - 1].to_owned()
    };
    !word.is_empty() && (find(&shown(word)) || (word.contains('"') && find(&shown(&word.replace('"', "\"\"")))))
}

/// The strings in `text` (`{:?}` output), which has all names in quotes. The rest of it has the names of Rust's
/// fields and variants (`ty`, `columns`, `Default`), which an object can have too.
fn quoted(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    let mut inside = false;
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                inside = !inside;
                out.push_str(if inside { "\"" } else { "\" " });
            }
            '\\' if inside => out.extend([c].into_iter().chain(chars.next())),
            // The character `'"'` starts no string.
            '\'' if !inside && chars.as_str().starts_with("\"'") => {
                chars.next();
                chars.next();
            }
            _ if inside => out.push(c),
            _ => {}
        }
    }
    out
}

/// The entries of `side` the base does not have or has otherwise.
fn changed<'a, K: Ord, V: Same>(base: &'a Map<K, V>, side: &'a Map<K, V>) -> impl Iterator<Item = (&'a K, &'a V)> {
    unlike(side, base, Same::same)
}

/// The entries of the base that `side` does not have or has otherwise.
fn replaced<'a, K: Ord, V: Same>(base: &'a Map<K, V>, side: &'a Map<K, V>) -> impl Iterator<Item = (&'a V, Option<&'a V>)> {
    unlike(base, side, Same::same).map(|(k, b)| (b, side.get(k)))
}

/// A table's definition without its own name and those of its parts.
fn anonymous(t: &TableDef) -> TableDef {
    let mut t = t.clone();
    (t.oid, t.schema, t.name) = (0, String::new(), String::new());
    t.columns.iter_mut().for_each(|c| {
        c.name.clear();
        c.not_null_name = None;
    });
    for c in &mut t.constraints {
        c.name.clear();
        if let ConstraintKind::ForeignKey { ref_table, .. } = &mut c.kind {
            *ref_table = QualName::new("", "");
        }
    }
    t.indexes.iter_mut().for_each(|i| i.name.clear());
    if let Some(m) = &mut t.matview {
        m.search_path.clear();
    }
    t
}

impl Gone {
    fn between(base: &Catalog, side: &Catalog) -> Gone {
        let mut g = Gone::default();
        for (b, now) in replaced(&base.schemas, &side.schemas) {
            if now.is_none() {
                g.schemas.insert(b.name.clone());
            }
        }
        // Relations are keyed by name: a renamed or moved one is found again by its OID.
        for (b, now) in replaced(&base.tables, &side.tables) {
            let still = now.filter(|n| n.oid == b.oid);
            if still.is_none() {
                g.relations.insert(b.qualified());
                g.names.insert(b.name.clone());
            }
            match still.cloned().or_else(|| side.table_by_oid(b.oid).cloned()) {
                None => {
                    g.oids.insert(b.oid);
                }
                Some(n) if only_indexes_differ(b, &n) => {
                    g.indexed.insert(b.oid);
                }
                Some(n) => {
                    if n.columns != b.columns || n.constraints != b.constraints {
                        g.changed.insert(b.oid);
                        g.changed_relations.insert(b.qualified());
                        g.reshaped.extend((!keeps_columns(b, &n)).then_some(b.oid));
                    }
                }
            }
        }
        for (b, now) in replaced(&base.views, &side.views) {
            g.relation(b.oid, QualName::new(&b.schema, &b.name), now.map(|n| n.oid), side);
            if now.is_some_and(|n| n.columns != b.columns || n.column_types != b.column_types) {
                g.changed.insert(b.oid);
                g.reshaped.insert(b.oid);
            }
        }
        for (b, now) in replaced(&base.sequences, &side.sequences) {
            g.relation(b.oid, QualName::new(&b.schema, &b.name), now.map(|n| n.oid), side);
        }
        for (b, now) in replaced(&base.types, &side.types) {
            let still = now.filter(|n| n.oid == b.oid).or_else(|| side.types.values().find(|t| t.oid == b.oid));
            g.object(b.oid, &b.name, still.map(|n| (n.schema == b.schema).then_some(n.name.as_str())));
        }
        for (b, now) in replaced(&base.functions, &side.functions) {
            g.object(b.oid, &b.name, now.map(|n| (n.schema == b.schema).then_some(n.name.as_str())));
        }
        for (b, now) in replaced(&base.collations, &side.collations) {
            g.object(b.oid, &b.name, now.map(|n| (n.schema == b.schema).then_some(n.name.as_str())));
        }
        for (b, now) in replaced(&base.roles, &side.roles) {
            g.object(b.oid, &b.name, now.filter(|n| n.oid == b.oid).map(|n| Some(n.name.as_str())));
        }
        for (b, now) in replaced(&base.extensions, &side.extensions) {
            let still = now.filter(|n| n.oid == b.oid);
            g.object(b.oid, &b.name, still.map(|n| Some(n.name.as_str())));
            // Its functions are called by name, so a call does not follow them.
            if still.is_none_or(|n| n.schema != b.schema) {
                g.names.extend(extension_names(&b.name));
            }
            if still.is_none() {
                g.variants.extend(extension_type_refs(&b.name));
            }
        }
        g
    }

    /// An object that is dropped (`now` is None), or now has a name (None: it moved to another schema).
    fn object(&mut self, oid: Oid, name: &str, now: Option<Option<&str>>) {
        match now {
            None => {
                self.oids.insert(oid);
                self.names.insert(name.to_owned());
            }
            Some(now) if now != Some(name) => {
                self.names.insert(name.to_owned());
            }
            Some(_) => {}
        }
    }

    fn relation(&mut self, oid: Oid, name: QualName, now: Option<Oid>, side: &Catalog) {
        if now == Some(oid) {
            return;
        }
        if side.relation_by_oid(oid).is_none() {
            self.oids.insert(oid);
        }
        self.names.insert(name.name.clone());
        self.relations.insert(name);
    }

    /// Whether something the other side's changes refer to is gone or is another now.
    fn breaks(&self, refs: &Refs) -> bool {
        let oid = |text: &str, oids: &BTreeSet<Oid>| oids.iter().any(|o| mentions(text, &o.to_string()));
        let name = |text: &str| {
            let text = quoted(text);
            self.names.iter().chain(&self.schemas).any(|n| mentions(&text, n))
        };
        !self.schemas.is_disjoint(&refs.schemas)
            || !self.oids.is_disjoint(&refs.rule_uses)
            || !self.reshaped.is_disjoint(&refs.rule_uses)
            || !self.oids.is_disjoint(&refs.kept)
            || !self.relations.is_disjoint(&refs.relations)
            || !self.changed_relations.is_disjoint(&refs.relations)
            || [&refs.text, &refs.acl, &refs.parents].into_iter().any(|t| oid(t, &self.oids) || name(t))
            || [&refs.text, &refs.parents].into_iter().any(|t| oid(t, &self.changed))
            || oid(&refs.parents, &self.indexed)
            || self.variants.iter().any(|v| mentions(&refs.text, v))
    }
}

// Appends values to a text of `Refs`.
// Writing to a String does not fail.
macro_rules! note {
    ($to:ident, $($v:expr),+) => { { $(let _ = std::fmt::Write::write_fmt(&mut $to, format_args!("{:?} ", $v));)+ } };
}

impl Refs {
    fn between(base: &Catalog, side: &Catalog) -> Refs {
        // `text` gets `exprs` at the end.
        let (mut text, mut exprs) = (String::new(), String::new());
        let (mut relations, mut schemas, mut rule_uses) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        let mut kept = BTreeSet::new();
        for (_, def) in changed(&base.tables, &side.tables) {
            schemas.insert(def.schema.clone());
            let mut t = anonymous(def);
            let had = base.table_by_oid(def.oid).and_then(|b| b.matview.as_ref());
            if had.zip(def.matview.as_ref()).is_some_and(|(b, m)| b.query == m.query && b.constants == m.constants)
                && let Some(mut m) = t.matview.take()
            {
                m.query.walk_leaves_mut(&mut |leaf| stored_relation(leaf, &mut kept));
            }
            for c in &mut t.columns {
                let ty = std::mem::replace(&mut c.ty, Type::Unknown);
                note!(text, ty);
            }
            note!(exprs, t);
            relations.extend(def.constraints.iter().filter_map(|c| match &c.kind {
                ConstraintKind::ForeignKey { ref_table, .. } => Some(ref_table.clone()),
                _ => None,
            }));
        }
        for (_, v) in changed(&base.views, &side.views) {
            schemas.insert(v.schema.clone());
            note!(text, v.column_types);
            if base.views.values().any(|b| b.oid == v.oid && b.query == v.query && b.constants == v.constants) {
                v.query.clone().walk_leaves_mut(&mut |leaf| stored_relation(leaf, &mut kept));
            } else {
                note!(exprs, v.query, v.constants);
            }
        }
        for (_, s) in changed(&base.sequences, &side.sequences) {
            schemas.insert(s.schema.clone());
            relations.extend(s.owned_by.iter().map(|(t, _)| QualName::new(&s.schema, t)));
        }
        for (_, t) in changed(&base.types, &side.types) {
            schemas.insert(t.schema.clone());
            match &t.kind {
                super::TypeDefKind::Domain { base, default, checks, .. } => {
                    note!(text, base);
                    note!(exprs, default, checks);
                }
                kind => note!(text, kind),
            }
        }
        for (_, f) in changed(&base.functions, &side.functions) {
            schemas.insert(f.schema.clone());
            // Postgres records what a SQL-standard body uses, and nothing for a string.
            let given: Vec<_> = f.args.iter().map(|a| &a.default).collect();
            let args: Vec<_> = f.args.iter().map(|a| &a.ty).collect();
            note!(text, args, f.ret);
            note!(exprs, given, f.extensions, f.aggregate);
            let Some(body) = &f.sql_body else { continue };
            if base.function_by_oid(f.oid).is_some_and(|b| b.sql_body.as_ref() == Some(body)) {
                for mut s in body.statements.iter().cloned() {
                    s.walk_leaves_mut(&mut |leaf| stored_relation(leaf, &mut kept));
                }
            } else {
                note!(exprs, body);
            }
        }
        for (_, t) in changed(&base.triggers, &side.triggers) {
            note!(exprs, t.table, t.when, t.when_functions, t.function, t.parent, t.constr_rel);
        }
        for (_, s) in changed(&base.statistics, &side.statistics) {
            schemas.insert(s.schema.clone());
            note!(exprs, s.table, s.exprs);
        }
        for (_, c) in changed(&base.casts, &side.casts) {
            note!(exprs, c.source, c.target, c.function);
        }
        for (_, c) in changed(&base.collations, &side.collations) {
            schemas.insert(c.schema.clone());
        }
        for (_, t) in changed(&base.event_triggers, &side.event_triggers) {
            note!(exprs, t.function);
        }
        for (_, r) in changed(&base.rules, &side.rules) {
            note!(exprs, r.table, r.condition, r.actions);
            rule_uses.extend(r.pins.relations.iter().chain(&r.pins.functions).map(|(_, oid)| *oid));
        }
        for (_, p) in changed(&base.policies, &side.policies) {
            note!(exprs, p.table, p.roles, p.using, p.with_check);
        }
        for (_, e) in changed(&base.extensions, &side.extensions) {
            schemas.insert(e.schema.clone());
        }
        for (_, m) in changed(&base.ext_members, &side.ext_members) {
            note!(exprs, m.ext, m.oid);
        }
        for (k, _) in changed(&base.partition_keys, &side.partition_keys) {
            note!(exprs, k, side.partition_keys[k]);
        }
        for (k, _) in changed(&base.row_security, &side.row_security) {
            note!(exprs, k);
        }
        text.push_str(&exprs);
        let (acl, parents, attached) = (Refs::acl(base, side), Refs::parents(base, side), Refs::attached(base, side));
        Refs { text, exprs, acl, parents, attached, left: Refs::left(base, side), relations, schemas, rule_uses, kept }
    }

    fn left(base: &Catalog, side: &Catalog) -> BTreeSet<Oid> {
        let partitions = changed(&side.partition_bounds, &base.partition_bounds).flat_map(|(k, v)| [*k, v.parent]);
        let children = base.inheritance.changed_parents(&side.inheritance).flat_map(|(k, v)| v.iter().chain([k]).copied());
        partitions.chain(children).collect()
    }

    fn attached(base: &Catalog, side: &Catalog) -> BTreeSet<Oid> {
        let indexes: BTreeSet<Oid> =
            changed(&base.index_parents, &side.index_parents).flat_map(|(k, _)| side.with_index_parents(*k)).collect();
        if indexes.is_empty() {
            return BTreeSet::new();
        }
        side.tables.values().filter(|t| t.indexes.iter().any(|i| indexes.contains(&i.oid))).map(|t| t.oid).collect()
    }

    fn parents(base: &Catalog, side: &Catalog) -> String {
        let mut parents = String::new();
        for (k, v) in changed(&base.partition_bounds, &side.partition_bounds) {
            note!(parents, k, v.parent);
        }
        // An index that becomes valid may make those above it valid.
        for (k, _) in changed(&base.index_parents, &side.index_parents) {
            for index in side.with_index_parents(*k) {
                note!(parents, index);
            }
        }
        for (k, v) in changed(&base.constraint_parents, &side.constraint_parents) {
            note!(parents, k, v);
        }
        for (k, v) in side.inheritance.changed_parents(&base.inheritance) {
            note!(parents, k, v);
        }
        parents
    }

    fn acl(base: &Catalog, side: &Catalog) -> String {
        let mut acl = String::new();
        for (_, s) in changed(&base.schemas, &side.schemas) {
            note!(acl, s.owner);
        }
        for (k, v) in changed(&base.owners, &side.owners) {
            note!(acl, k, v);
        }
        for (k, _) in changed(&base.comments, &side.comments) {
            note!(acl, k.1);
        }
        for (k, _) in changed(&base.db_role_settings, &side.db_role_settings) {
            note!(acl, k.1);
        }
        for g in not_in(&side.grants, &base.grants) {
            note!(acl, g.object, g.grantee, g.grantor);
        }
        for m in not_in(&side.members, &base.members) {
            note!(acl, m.0, m.1);
        }
        for d in not_in(&side.default_privileges, &base.default_privileges) {
            note!(acl, d.role, d.schema);
            for i in &d.items {
                note!(acl, i.grantee);
            }
        }
        for (_, o) in changed_owners(base, side) {
            note!(acl, o);
        }
        acl
    }
}

impl Catalog {
    /// `base`, `self` (changed since `base`) and `cur` (changed since `base` by others), each with the
    /// schema names the other side gave, as if `rename` had run on them: what a side has in, or refers to
    /// in, a schema follows it. None if neither side renamed a schema, and `Some(None)` if one cannot
    /// follow: its new name is taken, or a string that may name an object in it is left.
    pub fn follow_schemas(&self, base: &Catalog, cur: &Catalog, rename: SchemaRename) -> Option<Option<[Catalog; 3]>> {
        let (ours, theirs) = (self.renamed_schemas(base), cur.renamed_schemas(base));
        if ours.is_empty() && theirs.is_empty() {
            return None;
        }
        let follow = || {
            let new_base = base.with_schemas(&theirs, rename)?.with_schemas(&ours, rename)?;
            let (mine, cur) = (self.with_schemas(&theirs, rename)?, cur.with_schemas(&ours, rename)?);
            // Sequence and `reg*` names are strings.
            let left = |side: &Catalog, renamed: &[(Oid, Renamed)]| {
                let mut found = false;
                if !renamed.is_empty() {
                    side.definitions_since(&new_base).rewrite_names(&mut |leaf| {
                        if let Leaf::String(s) = leaf {
                            found |= renamed.iter().any(|(_, (old, _))| mentions(s, &old.name));
                        }
                    });
                }
                found
            };
            (!left(&mine, &theirs) && !left(&cur, &ours)).then_some([new_base, mine, cur])
        };
        Some(follow())
    }

    /// This catalog with the schemas that have another name in `later` under that name, if there are any,
    /// and those schemas.
    pub fn with_schemas_of(&self, later: &Catalog, rename: SchemaRename) -> Option<(Catalog, Vec<Oid>)> {
        let renamed = later.renamed_schemas(self);
        if renamed.is_empty() {
            return None;
        }
        Some((self.with_schemas(&renamed, rename)?, renamed.into_iter().map(|(oid, _)| oid).collect()))
    }

    /// The schemas of `base` with another name here.
    fn renamed_schemas(&self, base: &Catalog) -> Vec<(Oid, Renamed)> {
        let now = |b: &super::SchemaDef| self.schema_by_oid(b.oid).filter(|n| n.name != b.name);
        let name = |s: &super::SchemaDef| QualName::new("", &s.name);
        base.schemas.values().filter_map(|b| now(b).map(|n| (b.oid, (name(b), name(n))))).collect()
    }

    /// A copy with the schemas renamed, or None if it does not have one under its old name or has another
    /// of a new name.
    fn with_schemas(&self, renamed: &[(Oid, Renamed)], rename: SchemaRename) -> Option<Catalog> {
        let mut out = self.clone();
        if renamed.iter().any(|(oid, (old, _))| out.schema(&old.name).is_none_or(|s| s.oid != *oid)) {
            return None;
        }
        // All of them leave before the first arrives: names may be swapped. No user can take this name.
        let between = |oid: &Oid| format!("pg_renamed_{oid}");
        let swapped = renamed.iter().any(|(_, (_, new))| renamed.iter().any(|(_, (old, _))| old == new));
        for (oid, (old, new)) in renamed {
            rename(&mut out, &old.name, &if swapped { between(oid) } else { new.name.clone() }).ok()?;
        }
        for (oid, (_, new)) in renamed.iter().filter(|_| swapped) {
            rename(&mut out, &between(oid), &new.name).ok()?;
        }
        Some(out)
    }

    /// The functions of `base` with another name or schema here.
    pub fn renamed_functions(&self, base: &Catalog) -> Vec<(Oid, QualName)> {
        let moved = replaced(&base.functions, &self.functions).filter_map(|(b, now)| Some((b, now?)));
        let moved = moved.filter(|(b, n)| (&b.schema, &b.name) != (&n.schema, &n.name));
        moved.map(|(b, n)| (b.oid, QualName::new(&n.schema, &n.name))).collect()
    }

    /// As [`Catalog::follow_schemas`], for the functions a side renamed or moved: `base`, `self` and `cur`
    /// with the names the other side gave. None if there are none. `strict`: ours commits as if it had run
    /// before theirs, or the other way round, but not both, so nothing is followed when both sides renamed
    /// functions.
    pub fn follow_functions(&self, base: &Catalog, cur: &Catalog, rename: FunctionRename, strict: bool) -> Option<Option<[Catalog; 3]>> {
        let (ours, theirs) = (self.renamed_functions(base), cur.renamed_functions(base));
        if ours.is_empty() && theirs.is_empty() {
            return None;
        }
        let both = ours.iter().any(|(oid, _)| theirs.iter().any(|(o, _)| o == oid));
        // Dropped under the old name.
        let dropped = |renamed: &[(Oid, QualName)], other: &Catalog| renamed.iter().any(|(oid, _)| other.function_by_oid(*oid).is_none());
        if both || dropped(&ours, cur) || dropped(&theirs, self) {
            return Some(None);
        }
        // [`Catalog::rebase`] merges them unless one side's changes mention a function the other renamed.
        if strict && !ours.is_empty() && !theirs.is_empty() {
            return None;
        }
        // They went to a schema the other side no longer has.
        let schema_is_gone = |renamed: &[(Oid, QualName)], other: &Catalog| {
            renamed.iter().any(|(_, new)| {
                base.schemas.get(&new.schema).is_some_and(|b| other.schemas.get(&new.schema).is_none_or(|now| now.oid != b.oid))
            })
        };
        if schema_is_gone(&ours, cur) || schema_is_gone(&theirs, self) {
            return Some(None);
        }
        let with = |side: &Catalog, renamed: &[(Oid, QualName)]| {
            let mut out = side.clone();
            if !renamed.is_empty() {
                rename(&mut out, renamed);
            }
            out
        };
        let new_base = with(&with(base, &theirs), &ours);
        let (mine, cur) = (with(self, &theirs), with(cur, &ours));
        let left = |side: &Catalog, renamed: &[(Oid, QualName)]| side.definitions_since(&new_base).has_text_naming(base, renamed);
        Some((!left(&mine, &theirs) && !left(&cur, &ours)).then_some([new_base, mine, cur]))
    }

    /// Whether a string here may be the text of a `regproc` or `regprocedure` that names one of the
    /// functions by the name it has in `base`: those are not followed.
    fn has_text_naming(mut self, base: &Catalog, renamed: &[(Oid, QualName)]) -> bool {
        if renamed.is_empty() {
            return false;
        }
        let is_reg = |ty: &Type| matches!(ty, Type::Reg(RegKind::Proc | RegKind::Procedure));
        let mut reg = self.tables().any(|t| t.live_columns().any(|(_, c)| is_reg(&c.ty)));
        let mut named = false;
        self.rewrite_names(&mut |leaf| match leaf {
            Leaf::Type(ty) => reg |= matches!(ty.name.as_str(), "regproc" | "regprocedure"),
            Leaf::String(s) => named |= renamed.iter().filter_map(|(oid, _)| base.function_by_oid(*oid)).any(|f| mentions(s, &f.name)),
            _ => {}
        });
        reg && named
    }

    /// The types, functions, schemas and collations of `before` that are gone here.
    pub fn lost_objects(&self, before: &Catalog) -> Vec<Oid> {
        let types = replaced(&before.types, &self.types).map(|(b, _)| b.oid).filter(|oid| self.type_by_oid(*oid).is_none());
        let functions = replaced(&before.functions, &self.functions).filter(|(_, now)| now.is_none()).map(|(b, _)| b.oid);
        let schemas = replaced(&before.schemas, &self.schemas).map(|(b, _)| b.oid).filter(|oid| self.schema_by_oid(*oid).is_none());
        let collations = replaced(&before.collations, &self.collations).filter(|(_, now)| now.is_none()).map(|(b, _)| b.oid);
        types.chain(functions).chain(schemas).chain(collations).collect()
    }

    /// The tables and views of `before` that are gone here.
    pub fn lost_relations(&self, before: &Catalog) -> Vec<Oid> {
        let tables = replaced(&before.tables, &self.tables).map(|(b, _)| b.oid).filter(|oid| self.table_by_oid(*oid).is_none());
        let views = replaced(&before.views, &self.views).map(|(b, _)| b.oid).filter(|oid| self.views.by_oid(*oid).is_none());
        tables.chain(views).collect()
    }

    /// The definitions, but for sequences and roles, that are not as in `base`, in a catalog of their own.
    pub fn definitions_since(&self, base: &Catalog) -> Catalog {
        fn new<K: Ord + Clone, V: Same + Clone, M: FromIterator<(K, V)>>(base: &Map<K, V>, side: &Map<K, V>) -> M {
            changed(base, side).map(|(k, v)| (k.clone(), v.clone())).collect()
        }
        let mut only = Catalog::new();
        only.tables = new(&base.tables, &self.tables);
        only.views = new(&base.views, &self.views);
        only.types = new(&base.types, &self.types);
        only.functions = new(&base.functions, &self.functions);
        only.triggers = new(&base.triggers, &self.triggers);
        only.statistics = new(&base.statistics, &self.statistics);
        only.casts = new(&base.casts, &self.casts);
        only.collations = new(&base.collations, &self.collations);
        only.event_triggers = new(&base.event_triggers, &self.event_triggers);
        only.rules = new(&base.rules, &self.rules);
        only.policies = new(&base.policies, &self.policies);
        only.partition_keys = new(&base.partition_keys, &self.partition_keys);
        only
    }

    /// Whether a type or relation of `base`, whose rows are a type too, is gone or another here.
    pub fn redefines_types(&self, base: &Catalog) -> bool {
        replaced(&base.types, &self.types).next().is_some()
            || replaced(&base.tables, &self.tables).next().is_some()
            || replaced(&base.views, &self.views).next().is_some()
    }

    /// The index `oid` and those it is attached to, directly or not.
    fn with_index_parents(&self, oid: Oid) -> impl Iterator<Item = Oid> {
        std::iter::successors(Some(oid), |i| self.index_parent(*i))
    }

    /// Whether the relation, function, type or schema a grant names exists.
    fn has_object(&self, object: &GrantObject) -> bool {
        match object {
            GrantObject::Relation(o) | GrantObject::Column(o, _) => self.relation_by_oid(*o).is_some(),
            GrantObject::Function(o) => self.function_by_oid(*o).is_some(),
            GrantObject::Type(o) => self.type_by_oid(*o).is_some(),
            GrantObject::Schema(s) => self.schemas.contains_key(s),
            GrantObject::Database | GrantObject::Parameter(_) => false,
        }
    }

    /// This (the transaction's) catalog's changes since `base`, applied to `cur`, or `None` if the
    /// two conflict (see the module comment). `strict`: the two must be [`independent`], or
    /// one side have changed only owners of databases. `is_current` tells whether a name is that of the
    /// database the catalogs belong to. OIDs come from a counter the catalogs share, so the new
    /// objects of both sides never collide.
    pub fn rebase(&self, base: &Catalog, cur: &Catalog, strict: bool, is_current: &dyn Fn(&str) -> bool) -> Option<Catalog> {
        if only_database_owners(base, cur) {
            return merge_database_owners(base, cur, self, is_current);
        }
        if only_database_owners(base, self) {
            return merge_database_owners(base, self, cur, is_current);
        }
        if strict && stale_defaults(base, self, cur) {
            return None;
        }
        if strict && !only_closed_additions(base, cur) && !independent(base, self, cur) {
            return None;
        }
        // Each side's objects get the names the other gave to types and collations.
        let renames = [Renames::between(base, cur), Renames::between(base, self)];
        if renames.iter().any(|r| !r.is_empty()) {
            let [theirs, ours] = &renames;
            if theirs.schema_is_gone(base, self) || ours.schema_is_gone(base, cur) {
                return None;
            }
            let (new_base, cur) = (ours.applied(&theirs.applied(base)?)?, ours.applied(cur)?);
            let mine = theirs.applied(self)?;
            if theirs.in_text(&Refs::between(&new_base, &mine)) || ours.in_text(&Refs::between(&new_base, &cur)) {
                return None;
            }
            return mine.merge(&new_base, &cur, strict, is_current);
        }
        self.merge(base, cur, strict, is_current)
    }

    fn merge(&self, base: &Catalog, cur: &Catalog, strict: bool, is_current: &dyn Fn(&str) -> bool) -> Option<Catalog> {
        if Gone::between(base, cur).breaks(&Refs::between(base, self)) || Gone::between(base, self).breaks(&Refs::between(base, cur)) {
            return None;
        }
        if database_grants_conflict(base, cur, self, is_current) || database_grants_conflict(base, self, cur, is_current) {
            return None;
        }
        // Every field is named, with no `..`: see the module comment.
        let mut out = cur.clone();
        let Catalog {
            schemas,
            tables,
            views,
            sequences,
            types,
            functions,
            triggers,
            statistics,
            casts,
            collations,
            event_triggers,
            rules,
            roles,
            db_role_settings,
            database_owners: owners_of_databases,
            owners,
            extensions,
            ext_members,
            comments,
            partition_keys,
            partition_bounds,
            policies,
            row_security,
            index_parents,
            constraint_parents,
            array_names,
            members,
            grants,
            default_privileges,
            inheritance,
            names_in_flight: _,
            next_oid: _,
        } = &mut out;
        let merged = map(&base.schemas, &self.schemas, schemas, never)
            && map(&base.tables, &self.tables, tables, both_indexed)
            && map(&base.views, &self.views, views, never)
            && map(&base.sequences, &self.sequences, sequences, never)
            && map(&base.types, &self.types, types, never)
            && map(&base.functions, &self.functions, functions, |b, o, c| if strict { None } else { both_renamed(b, o, c) })
            && map(&base.triggers, &self.triggers, triggers, never)
            && map(&base.statistics, &self.statistics, statistics, never)
            && map(&base.casts, &self.casts, casts, never)
            && map(&base.collations, &self.collations, collations, never)
            && map(&base.event_triggers, &self.event_triggers, event_triggers, never)
            && map(&base.rules, &self.rules, rules, never)
            && map(&base.roles, &self.roles, roles, never)
            && map(&base.db_role_settings, &self.db_role_settings, db_role_settings, never)
            && database_owners(&base.database_owners, &self.database_owners, &cur.database_owners, owners_of_databases)
            && map(&base.owners, &self.owners, owners, never)
            && map(&base.extensions, &self.extensions, extensions, never)
            && map(&base.ext_members, &self.ext_members, ext_members, never)
            && map(&base.comments, &self.comments, comments, |_, ours, _| Some(ours.clone()))
            && map(&base.partition_keys, &self.partition_keys, partition_keys, never)
            && map(&base.partition_bounds, &self.partition_bounds, partition_bounds, never)
            && map(&base.policies, &self.policies, policies, never)
            && map(&base.row_security, &self.row_security, row_security, never)
            && map(&base.index_parents, &self.index_parents, index_parents, never)
            && map(&base.constraint_parents, &self.constraint_parents, constraint_parents, never)
            && map(&base.array_names, &self.array_names, array_names, never)
            && inheritance.merge(&base.inheritance, &self.inheritance)
            && list(&base.members, &self.members, members, |a, b| (&a.0, &a.1) == (&b.0, &b.1))
            && list(&base.grants, &self.grants, grants, same_key)
            && list(&base.default_privileges, &self.default_privileges, default_privileges, |a, b| {
                (&a.role, &a.schema, a.kind) == (&b.role, &b.schema, b.kind)
            });
        (merged && out.names_are_unique() && !out.nests_types(base, self, cur)).then_some(out)
    }

    /// Whether a type contains itself here, but in neither of the `sides` that were merged.
    fn nests_types(&self, base: &Catalog, ours: &Catalog, theirs: &Catalog) -> bool {
        // Nothing of the base refers to a type that is new, so each side must have changed one it had.
        if !ours.redefines_types(base) || !theirs.redefines_types(base) {
            return false;
        }
        let nested = self.nested_types();
        !nested.is_empty() && !nested.is_subset(&(&ours.nested_types() | &theirs.nested_types()))
    }

    /// The types and row types that contain themselves, or one that does.
    fn nested_types(&self) -> BTreeSet<Oid> {
        use super::TypeDefKind::{Composite, Domain, Enum, Multirange, Range};
        let types = self.types.values().map(|t| {
            let members = match &t.kind {
                Enum { .. } => Vec::new(),
                Composite { fields, .. } => fields.iter().filter_map(|f| made_of(&f.ty)).collect(),
                Domain { base, .. } => Vec::from_iter(made_of(base)),
                Range { subtype, .. } | Multirange { subtype, .. } => Vec::from_iter(made_of(subtype)),
            };
            (t.oid, members)
        });
        let tables = self
            .tables
            .values()
            .map(|t| (super::rowtype_oid(t.oid), t.live_columns().filter_map(|(_, c)| made_of(&c.ty)).collect::<Vec<_>>()));
        let views = self
            .views
            .values()
            .map(|v| (super::rowtype_oid(v.oid), v.column_types.iter().filter_map(|(ty, _)| made_of(ty)).collect::<Vec<_>>()));
        let mut left: BTreeMap<Oid, Vec<Oid>> = types.chain(tables).chain(views).collect();
        // Those made of nothing that is left leave, until none does.
        loop {
            let of: BTreeSet<Oid> = left.keys().copied().collect();
            left.retain(|_, members| members.iter().any(|m| of.contains(m)));
            if left.len() == of.len() {
                return of;
            }
        }
    }

    /// Whether the relation `oid` differs from `base`'s, or the rules its rows obey or its partitions
    /// do. False for one `base` does not have.
    pub fn relation_changed(&self, base: &Catalog, oid: Oid) -> bool {
        let Some(before) = base.relation_by_oid(oid) else { return false };
        self.relation_by_oid(oid).as_ref() != Some(&before)
            || self.row_rules_changed(base, oid)
            || self.table_by_oid(oid).is_some_and(|t| self.types_changed(base, t, PartialEq::ne))
            || self.partition_bounds_under(oid) != base.partition_bounds_under(oid)
    }

    fn partition_bounds_under(&self, parent: Oid) -> Vec<(&Oid, &super::PartitionOf)> {
        self.partition_bounds.iter().filter(|(_, of)| of.parent == parent).collect()
    }

    /// Whether `oid` is a default partition, or below one, whose rows other partitions may hold now.
    fn default_partition_shrank(&self, base: &Catalog, oid: Oid) -> bool {
        let mut table = oid;
        while let Some(of) = base.partition_bounds.get(&table) {
            if of.bound == super::PartitionBound::Default
                && self.partition_bounds_under(of.parent) != base.partition_bounds_under(of.parent)
            {
                return true;
            }
            table = of.parent;
        }
        false
    }

    /// Whether `oid`, or a partitioned table above it, was attached to a parent since `base`: its rows
    /// have a new bound to obey.
    fn attached_since(&self, base: &Catalog, oid: Oid) -> bool {
        let of = |c: &Catalog, t: Oid| c.partition_bounds.get(&t).cloned();
        std::iter::once(oid).chain(self.partition_ancestors(oid)).any(|t| of(self, t).is_some_and(|now| of(base, t) != Some(now)))
    }

    /// Whether a domain or a composite or row type that a column of `table` is of, or is made of, was
    /// dropped or `differs` from `base`'s.
    fn types_changed(&self, base: &Catalog, table: &TableDef, differs: TypeDiffers) -> bool {
        self.types_changed_under(base, self, table, differs)
    }

    /// The tables of `user`, another catalog changed since `base`, with a column `base` does not have
    /// whose stored values may not be ones of its type as it is here.
    pub fn new_columns_of_changed_types(&self, base: &Catalog, user: &Catalog) -> Vec<Oid> {
        if unlike(&base.types, &self.types, Same::same).next().is_none()
            && unlike(&base.tables, &self.tables, Same::same).next().is_none()
            && unlike(&base.views, &self.views, Same::same).next().is_none()
        {
            return Vec::new();
        }
        let is_new = |t: &TableDef| {
            let before = base.table_by_oid(t.oid);
            let had = |slot: usize, c: &super::ColumnDef| before.and_then(|b| b.columns.get(slot)).is_some_and(|b| b.ty == c.ty);
            t.live_columns().any(|(slot, c)| !had(slot, c))
        };
        let tables = changed(&base.tables, &user.tables).map(|(_, t)| t).filter(|t| is_new(t));
        tables.filter(|t| self.types_changed_under(base, user, t, new_values_break)).map(|t| t.oid).collect()
    }

    /// [`Catalog::types_changed`] for a table of the catalog `user`, which has types of its own.
    fn types_changed_under(&self, base: &Catalog, user: &Catalog, table: &TableDef, differs: TypeDiffers) -> bool {
        use super::TypeDefKind::{Composite, Domain};
        let mut changed: Vec<Oid> = replaced(&base.types, &self.types)
            .filter(|(b, _)| matches!(b.kind, Domain { .. } | Composite { .. }))
            .filter(|(b, _)| self.types.values().find(|t| t.oid == b.oid).is_none_or(|t| differs(&b.kind, &t.kind)))
            .map(|(b, _)| b.oid)
            .collect();
        let fields = |t: &TableDef| t.live_columns().map(|(slot, c)| (slot, c.ty.clone(), c.typmod)).collect::<Vec<_>>();
        changed.extend(
            replaced(&base.tables, &self.tables)
                .filter(|(b, _)| self.table_by_oid(b.oid).is_some_and(|t| fields(t) != fields(b)))
                .map(|(b, _)| super::rowtype_oid(b.oid)),
        );
        changed.extend(
            replaced(&base.views, &self.views)
                .filter(|(b, now)| now.is_some_and(|v| v.oid == b.oid && v.column_types != b.column_types))
                .map(|(b, _)| super::rowtype_oid(b.oid)),
        );
        if changed.is_empty() {
            return false;
        }
        let uses = |shown: &str, changed: &[Oid]| changed.iter().any(|o| mentions(shown, &o.to_string()));
        // Types over a changed one count too, and the row types of relations with such a column.
        let mut before = 0;
        while before != changed.len() {
            before = changed.len();
            let types = user.types.values().map(|t| (t.oid, format!("{:?}", t.kind)));
            let tables = user.tables.values().map(|t| (super::rowtype_oid(t.oid), format!("{:?}", fields(t))));
            let views = user.views.values().map(|v| (super::rowtype_oid(v.oid), format!("{:?}", v.column_types)));
            let over = types.chain(tables).chain(views).filter(|(oid, shown)| !changed.contains(oid) && uses(shown, &changed));
            let over: Vec<Oid> = over.map(|(oid, _)| oid).collect();
            changed.extend(over);
        }
        table.live_columns().any(|(_, c)| uses(&format!("{:?}", c.ty), &changed))
    }

    /// Whether the rules rows of the table `oid` obey differ from `base`'s: its columns,
    /// constraints, triggers, rules, row security, the domains and composite types of its columns, its partition bound,
    /// the partitions beside a default partition, or the foreign keys that refer to it or to a
    /// partitioned table above it. Rows written under the old ones cannot be committed. (Indexes
    /// are checked at COMMIT.)
    pub fn row_rules_changed(&self, base: &Catalog, oid: Oid) -> bool {
        let Some(before) = base.table_by_oid(oid) else { return false };
        let Some(now) = self.table_by_oid(oid) else { return true };
        let constraints = |t: &TableDef| -> Vec<(Oid, ConstraintKind)> { t.constraints.iter().map(|c| (c.oid, c.kind.clone())).collect() };
        let columns = |t: &TableDef| -> Vec<super::ColumnDef> {
            let mut cols = t.columns.clone();
            cols.iter_mut().for_each(|c| (c.stattarget, c.not_null_validated) = (None, true));
            cols
        };
        let triggers = |c: &Catalog| -> Vec<Arc<super::TriggerDef>> { c.triggers.values().filter(|t| t.table == oid).cloned().collect() };
        let rules = |c: &Catalog| -> Vec<Arc<super::RuleDef>> { c.rules.values().filter(|r| r.table == oid).cloned().collect() };
        let referrers = |c: &Catalog, t: &TableDef| -> BTreeSet<Oid> {
            // A key to a partitioned table refers to the rows of its partitions.
            let mut names = vec![t.qualified()];
            names.extend(c.partition_ancestors(t.oid).into_iter().filter_map(|a| c.table_by_oid(a)).map(|t| t.qualified()));
            c.tables
                .values()
                .flat_map(|t| &t.constraints)
                .filter(|c| matches!(&c.kind, ConstraintKind::ForeignKey { ref_table, .. } if names.contains(ref_table)))
                .map(|c| c.oid)
                .collect()
        };
        (!Arc::ptr_eq(before, now) && (columns(before) != columns(now) || constraints(before) != constraints(now)))
            || triggers(base) != triggers(self)
            || rules(base) != rules(self)
            || base.row_security.get(&oid) != self.row_security.get(&oid)
            || self.default_partition_shrank(base, oid)
            || self.attached_since(base, oid)
            || self.types_changed(base, now, stored_values_break)
            || !referrers(self, now).is_subset(&referrers(base, before))
    }

    /// The tables above `table`, partitioned ones and inheritance parents, each once.
    fn tables_above(&self, table: Oid) -> Vec<Oid> {
        let mut out: Vec<Oid> = Vec::new();
        let mut next = vec![table];
        while let Some(t) = next.pop() {
            for parent in self.partition_of(t).map(|p| p.parent).into_iter().chain(self.inherit_parents(t).iter().copied()) {
                if !out.contains(&parent) {
                    out.push(parent);
                    next.push(parent);
                }
            }
        }
        out
    }

    /// Whether `base` may not describe the rows of the table `oid`, or what they must satisfy: the table is
    /// gone, or its definition (all but its indexes), its partition bound, its inheritance parents, those of a
    /// table above it, the partitions below it or anything an expression can use are others. Any difference
    /// counts, also one that would not matter: that costs a `40001` to retry, a missed one a violation that
    /// does not exist.
    pub fn row_layout_changed(&self, base: &Catalog, oid: Oid) -> bool {
        fn differ<K: Ord, V: Same>(a: &Map<K, V>, b: &Map<K, V>) -> bool {
            a.len() != b.len() || unlike(a, b, Same::same).next().is_some()
        }
        if base.table_by_oid(oid).is_none() {
            return false;
        }
        // Every field is named, with no `..`: a new one is compared below or left out on purpose.
        let Catalog {
            // What an expression can use. An added one counts too: it can be the better match for a name.
            types,
            functions,
            casts,
            collations,
            extensions,
            // As row types, and `tables` also as what is checked.
            tables,
            views,
            // Which tables a check reaches, and by which bounds: compared for this table and those above it.
            partition_keys,
            partition_bounds,
            inheritance: _, // `inherit_parents`; the rest says where columns and constraints come from.
            // Names a `reg*` cast looks up for each row. Not compared, and neither are added tables: most
            // checks use none, and all would get more `40001`s.
            schemas: _,
            sequences: _,
            roles: _,
            // Not used to check the rows there are.
            triggers: _,
            event_triggers: _,
            rules: _,
            policies: _,
            row_security: _,
            statistics: _,
            index_parents: _,
            constraint_parents: _,
            array_names: _,
            ext_members: _,
            comments: _,
            members: _,
            grants: _,
            default_privileges: _,
            db_role_settings: _,
            database_owners: _,
            owners: _,
            names_in_flight: _,
            next_oid: _,
        } = base;
        let expressions = differ(types, &self.types)
            || differ(functions, &self.functions)
            || differ(casts, &self.casts)
            || differ(collations, &self.collations)
            || differ(extensions, &self.extensions)
            || replaced(tables, &self.tables).any(|(b, now)| now.is_none_or(|n| n.oid != b.oid || n.columns != b.columns))
            || replaced(views, &self.views).next().is_some();
        let same_table = |t: Oid| {
            let same_definition = match (base.table_by_oid(t), self.table_by_oid(t)) {
                (Some(before), Some(now)) => Arc::ptr_eq(before, now) || only_indexes_differ(before, now),
                _ => false,
            };
            same_definition
                && partition_keys.get(&t) == self.partition_keys.get(&t)
                && partition_bounds.get(&t) == self.partition_bounds.get(&t)
                && base.inherit_parents(t) == self.inherit_parents(t)
        };
        let partitions = |c: &Catalog| c.partition_descendants(oid).iter().map(|t| t.oid).collect::<BTreeSet<_>>();
        // With equal parents on the way up, the tables above are the same in both.
        expressions || !std::iter::once(oid).chain(base.tables_above(oid)).all(same_table) || partitions(self) != partitions(base)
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
        // The types and functions of installed extensions live in the extension's schema.
        let ext = extension_objects(self);
        // An array type makes way for a type of its name, so it takes none.
        for (schema, name) in ext.types.iter().filter(|(_, n)| !n.starts_with('_')) {
            ok &= add(&mut types, schema, name);
        }
        for (schema, name, args) in &ext.functions {
            ok &= seen.insert(format!("fn {schema}.{name}{args:?}"));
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

/// Whether a type's definition is the same but for added enum labels.
fn same_or_grown(before: &super::TypeDefKind, now: &super::TypeDefKind) -> bool {
    use super::TypeDefKind::Enum;
    match (before, now) {
        (Enum { labels: had }, Enum { labels }) => had.iter().all(|l| labels.contains(l)),
        _ => before == now,
    }
}

/// Compares a type's definition before and now.
type TypeDiffers = fn(&super::TypeDefKind, &super::TypeDefKind) -> bool;

/// Whether values stored as `before` may not be ones of `now`: a domain has a NOT NULL or a validated
/// CHECK constraint it did not have (one added `NOT VALID` does not apply to the rows there are), or a
/// composite type has other attributes (a renamed one is the same).
fn stored_values_break(before: &super::TypeDefKind, now: &super::TypeDefKind) -> bool {
    use super::TypeDefKind::{Composite, Domain};
    match (before, now) {
        (Domain { not_null: had_not_null, checks: had, .. }, Domain { not_null, checks, .. }) => {
            (not_null.is_some() && had_not_null.is_none())
                || checks.iter().any(|c| c.validated && !had.iter().any(|h| h.oid == c.oid && h.validated))
        }
        (Composite { fields: had, .. }, Composite { fields, .. }) => !had.iter().map(|f| &f.ty).eq(fields.iter().map(|f| &f.ty)),
        _ => true,
    }
}

/// [`stored_values_break`] for values nobody has rewritten or checked: they have no value for an attribute
/// that is a new one in the place of one that was dropped, and another type modifier may refuse them.
fn new_values_break(before: &super::TypeDefKind, now: &super::TypeDefKind) -> bool {
    use super::TypeDefKind::Composite;
    let other = match (before, now) {
        (Composite { fields: had, .. }, Composite { fields, .. }) => {
            !had.iter().map(|f| (f.id, f.typmod)).eq(fields.iter().map(|f| (f.id, f.typmod)))
        }
        _ => false,
    };
    other || stored_values_break(before, now)
}

/// The user type `ty` is or is an array of.
fn made_of(ty: &Type) -> Option<Oid> {
    match ty {
        Type::Array(element) => made_of(element),
        Type::Domain(oid) | Type::Composite(oid) | Type::Range(oid) | Type::Multirange(oid) => Some(*oid),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Catalog, GrantObject, mentions, quoted};
    use crate::{ColumnDef, IndexDef, QualName, RoleDef, SequenceDef, TableDef};
    use pgmem_types::Type;

    #[test]
    fn names_are_looked_for_in_strings_only() {
        let text = format!("{:?} {:?} {:?}", ColumnDef::new("a \"b\" c\\", Type::Int4), '"', Some("d"));
        assert!(mentions(&text, "ty") && !mentions(&quoted(&text), "ty"), "{text}");
        for name in ["a \"b\" c\\", "b", "d"] {
            assert!(mentions(&quoted(&text), name), "{name} in {}", quoted(&text));
        }
        // Two strings are not one name.
        assert!(!mentions(&quoted(r#"["a", "b"]"#), "a b"));
    }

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
        ours.rebase(base, theirs, false, &|name| name == "kept")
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
        assert!(other.rebase(&base, &other, true, &|_| false).is_none(), "neither side changed only owners");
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

    fn add_table(c: &mut Catalog, schema: &str, name: &str) {
        let mut t = TableDef::empty(schema, name);
        t.oid = c.alloc_oid();
        t.columns.push(ColumnDef::new("i", Type::Int4));
        c.create_table(t).expect("a new table");
    }

    fn btree(oid: u32, name: &str) -> IndexDef {
        IndexDef {
            method: "btree".into(),
            opclasses: Vec::new(),
            key_options: Vec::new(),
            oid,
            name: name.into(),
            columns: vec![0],
            exprs: Vec::new(),
            include: Vec::new(),
            unique: false,
            primary: false,
            nulls_not_distinct: false,
            predicate: None,
            clustered: false,
            replica: false,
            stattargets: Vec::new(),
            reloptions: Vec::new(),
            valid: true,
            ready: true,
        }
    }

    fn add_index(c: &mut Catalog, table: &str, name: &str) {
        let table = QualName::new("public", table);
        let mut t = (**c.table_q(&table).expect("the table")).clone();
        t.indexes.push(btree(c.alloc_oid(), name));
        c.replace_table(&table, t);
    }

    #[test]
    fn words_are_found_as_the_text_shows_them() {
        let text = format!("{:?}", "SELECT f(x) FROM \"a\"\"b\" WHERE t_id = 16400");
        for (word, found) in [("f", true), ("t", false), ("t_id", true), ("a\"b", true), ("1640", false), ("16400", true), ("", false)] {
            assert_eq!(mentions(&text, word), found, "{word}");
        }
    }

    #[test]
    fn indexes_of_one_table_merge_and_its_other_changes_do_not() {
        let base = changed(&Catalog::new(), |c| add_table(c, "public", "t"));
        let ours = changed(&base, |c| add_index(c, "t", "ix1"));
        let theirs = changed(&base, |c| add_index(c, "t", "ix2"));
        let merged = rebase(&ours, &base, &theirs).expect("two indexes");
        let names: Vec<_> = merged.table_q(&QualName::new("public", "t")).expect("t").indexes.iter().map(|i| i.name.clone()).collect();
        assert_eq!(names, ["ix2", "ix1"]);
        assert!(ours.rebase(&base, &theirs, true, &|_| false).is_some(), "neither index is made for the other's table as it was");
        let renamed = changed(&base, |c| {
            let old = QualName::new("public", "t");
            let mut t = (**c.table_q(&old).expect("t")).clone();
            t.name = "u".into();
            c.replace_table(&old, t);
        });
        assert!(rebase(&ours, &base, &renamed).is_none());
    }

    /// A transaction that keeps its snapshot's catalog may have made an object for a table as it was.
    #[test]
    fn a_strict_merge_needs_what_the_other_side_uses_unchanged() {
        let base = changed(&Catalog::new(), |c| {
            add_table(c, "public", "t");
            add_table(c, "public", "u");
        });
        let with_column = |table: &str| {
            changed(&base, |c| {
                let name = QualName::new("public", table);
                let mut t = (**c.table_q(&name).expect("the table")).clone();
                t.columns.push(ColumnDef::new("x", Type::Int4));
                c.replace_table(&name, t);
            })
        };
        let sequence = changed(&base, |c| {
            let mut s = SequenceDef::new("public", "s", Type::Int8);
            s.oid = c.alloc_oid();
            s.owned_by = Some(("t".into(), "i".into()));
            c.create_sequence(s).expect("a new sequence");
        });
        for (table, merges) in [("t", false), ("u", true)] {
            let altered = with_column(table);
            assert_eq!(sequence.rebase(&base, &altered, true, &|_| false).is_some(), merges, "{table} changed by theirs");
            assert_eq!(altered.rebase(&base, &sequence, true, &|_| false).is_some(), merges, "{table} changed by ours");
        }
    }

    #[test]
    fn drops_merge_unless_the_other_side_uses_the_object() {
        let base = changed(&Catalog::new(), |c| {
            add_table(c, "public", "t");
            add_table(c, "public", "u");
        });
        let dropped = changed(&base, |c| {
            c.drop_table(&QualName::new("public", "t"));
        });
        let unrelated = changed(&base, |c| {
            c.drop_table(&QualName::new("public", "u"));
        });
        let merged = rebase(&dropped, &base, &unrelated).expect("two drops");
        assert_eq!(merged.tables().count(), 0);
        let owner = changed(&base, |c| {
            let mut s = SequenceDef::new("public", "s", Type::Int8);
            s.oid = c.alloc_oid();
            s.owned_by = Some(("t".into(), "i".into()));
            c.create_sequence(s).expect("a new sequence");
        });
        assert!(rebase(&owner, &base, &dropped).is_none());
        assert!(rebase(&dropped, &base, &owner).is_none());
    }

    #[test]
    fn an_extension_goes_or_moves_only_without_new_users_of_its_members() {
        let base = changed(&Catalog::new(), |c| {
            let oid = c.alloc_oid();
            let (name, schema, version) = ("citext".to_owned(), "public".to_owned(), "1.6".to_owned());
            c.put_extension(super::super::ExtensionDef { oid, name, schema, version });
        });
        let with_table = |ty: Type, default: Option<&str>| {
            changed(&base, |c| {
                let mut t = TableDef::empty("public", "t");
                t.oid = c.alloc_oid();
                let mut column = ColumnDef::new("c", ty.clone());
                column.default = default.map(|ty| pgmem_ir::Expr::TypedString { ty: pgmem_ir::TypeName::simple(ty), value: "x".into() });
                t.columns.push(column);
                c.create_table(t).expect("a new table");
            })
        };
        let dropped = changed(&base, |c| {
            c.drop_extension("citext");
        });
        let moved = changed(&base, |c| {
            let mut e = c.extension("citext").expect("the extension").clone();
            e.schema = "pg_catalog".into();
            c.put_extension(e);
        });
        let (column, array) = (with_table(Type::CiText, None), with_table(Type::array_of(Type::CiText), None));
        let (named, unrelated) = (with_table(Type::Text, Some("citext")), with_table(Type::Text, None));
        // (theirs, merges with a drop, with a move): a column holds the type itself, an expression its name.
        for (table, drop, moves) in [(&column, false, true), (&array, false, true), (&named, false, false), (&unrelated, true, true)] {
            assert_eq!(rebase(&dropped, &base, table).is_some(), drop);
            assert_eq!(rebase(table, &base, &dropped).is_some(), drop);
            assert_eq!(rebase(&moved, &base, table).is_some(), moves);
            assert_eq!(rebase(table, &base, &moved).is_some(), moves);
        }
    }
}
