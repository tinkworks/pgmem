//! What a statement's catalog changes insert into and update in Postgres' system catalogs: the
//! names the unique indexes there keep apart, and the rows two transactions cannot both update.
//! Another open transaction that has one of them makes the statement wait.

use crate::merge::{extension_functions, extension_type_names};
use crate::{Catalog, Grant, GrantObject, Oid, QualName, TypeDefKind};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// `pg_authid.oid` of the bootstrap superuser, which the catalog does not list.
const BOOTSTRAP_ROLE_OID: Oid = 10;

pub const CLASS_NAME_INDEX: &str = "pg_class_relname_nsp_index";
const TYPE_NAME_INDEX: &str = "pg_type_typname_nsp_index";

/// An entry of a unique index of a system catalog.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CatalogName {
    pub index: &'static str,
    /// Identifies the entry within the index; `schema.name` for relations and types.
    pub key: String,
    /// The entry as the DETAIL of a unique violation shows it: `(columns)=(values)`.
    pub shown: String,
}

/// A row of a system catalog that DDL updates without a relation lock that keeps others out.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CatalogRow {
    /// A function, type, schema, role, ..., or a relation as far as its grants go.
    Object(Oid),
    /// The grants on a column.
    Column(Oid, i16),
    Database,
    Parameter(String),
    /// Default privileges by role, schema and kind of object.
    DefaultPrivileges(String, Option<String>, char),
}

/// The entries of `map` that `other` does not have or has otherwise.
fn differing<'a, K: Ord, V: PartialEq>(map: &'a BTreeMap<K, Arc<V>>, other: &'a BTreeMap<K, Arc<V>>) -> impl Iterator<Item = &'a V> {
    unlike(map, other, |a, b| Arc::ptr_eq(a, b) || a == b).map(|(_, v)| &**v)
}

/// The entries of `map` that `other` does not have or has otherwise, in one walk over both: most
/// catalogs compared differ in a few entries. None at once for a map the two catalogs share.
pub(crate) fn unlike<'a, K: Ord, V>(
    map: &'a BTreeMap<K, V>,
    other: &'a BTreeMap<K, V>,
    same: impl Fn(&V, &V) -> bool + 'a,
) -> impl Iterator<Item = (&'a K, &'a V)> {
    let shared = std::ptr::eq(map, other);
    let mut others = other.iter().peekable();
    map.iter().take_while(move |_| !shared).filter(move |(k, v)| {
        loop {
            let Some((o, other)) = others.peek() else { return true };
            match o.cmp(k) {
                Ordering::Less => {
                    others.next();
                }
                Ordering::Equal => {
                    let unlike = !same(v, other);
                    others.next();
                    return unlike;
                }
                Ordering::Greater => return true,
            }
        }
    })
}

/// The items of `list` that are not in `other`. Lists that grew at the end or lost an item, as
/// catalogs' do, are compared in one pass.
pub(crate) fn not_in<'a, T: PartialEq>(list: &'a [T], other: &[T]) -> Vec<&'a T> {
    let start = list.iter().zip(other).take_while(|(a, b)| a == b).count();
    let (list, other) = (&list[start..], &other[start..]);
    let end = list.iter().rev().zip(other.iter().rev()).take_while(|(a, b)| a == b).count();
    let other = &other[..other.len() - end];
    list[..list.len() - end].iter().filter(|i| !other.contains(i)).collect()
}

impl Catalog {
    fn row_of_grant(&self, g: &Grant) -> Option<CatalogRow> {
        Some(match &g.object {
            GrantObject::Relation(o) | GrantObject::Function(o) | GrantObject::Type(o) => CatalogRow::Object(*o),
            GrantObject::Column(o, n) => CatalogRow::Column(*o, *n),
            GrantObject::Schema(s) => CatalogRow::Object(self.namespace_oid(s)?),
            GrantObject::Database => CatalogRow::Database,
            GrantObject::Parameter(p) => CatalogRow::Parameter(p.clone()),
        })
    }

    /// The names of the entries this catalog has otherwise than `other`, with their OIDs, in the
    /// order Postgres inserts them.
    fn names_unlike(&self, other: &Catalog) -> Vec<(CatalogName, Oid)> {
        let ns = |schema: &str| self.namespace_oid(schema).unwrap_or(0);
        let one = |index, key: String, columns: &str, values: String| CatalogName { index, key, shown: format!("({columns})=({values})") };
        let mut out = Vec::new();
        for (k, e) in self.extensions.iter().filter(|(k, e)| other.extensions.get(*k) != Some(e)) {
            out.push((one("pg_extension_name_index", k.clone(), "extname", k.clone()), e.oid));
            out.extend(extension_type_names(k).map(|n| (self.type_name_entry(&e.schema, &n), e.oid)));
            out.extend(extension_functions(k).map(|(_, n, args)| (self.function_name_entry(&e.schema, n, args), e.oid)));
        }
        for r in differing(&self.roles, &other.roles) {
            out.push((one("pg_authid_rolname_index", r.name.clone(), "rolname", r.name.clone()), r.oid));
        }
        for (k, s) in self.schemas.iter().filter(|(k, s)| other.schemas.get(*k) != Some(s)) {
            out.push((one("pg_namespace_nspname_index", k.clone(), "nspname", k.clone()), s.oid));
        }
        for s in differing(&self.sequences, &other.sequences) {
            out.push((self.class_name_entry(&s.schema, &s.name), s.oid));
        }
        let row_type = |out: &mut Vec<(CatalogName, Oid)>, schema: &str, name: &str, oid: Oid| {
            out.push((self.type_name_entry(schema, name), oid));
            out.push((self.type_name_entry(schema, &self.array_type_name(oid, name)), oid));
        };
        for t in differing(&self.tables, &other.tables) {
            row_type(&mut out, &t.schema, &t.name, t.oid);
            out.push((self.class_name_entry(&t.schema, &t.name), t.oid));
            out.extend(t.indexes.iter().map(|i| (self.class_name_entry(&t.schema, &i.name), i.oid)));
        }
        for v in differing(&self.views, &other.views) {
            row_type(&mut out, &v.schema, &v.name, v.oid);
            out.push((self.class_name_entry(&v.schema, &v.name), v.oid));
        }
        for t in differing(&self.types, &other.types) {
            row_type(&mut out, &t.schema, &t.name, t.oid);
            if let TypeDefKind::Composite { relid, .. } = &t.kind {
                out.push((self.class_name_entry(&t.schema, &t.name), *relid));
            }
        }
        for s in differing(&self.statistics, &other.statistics) {
            out.push((self.name_entry("pg_statistic_ext_name_index", "stxname, stxnamespace", &s.schema, &s.name), s.oid));
        }
        for f in differing(&self.functions, &other.functions) {
            let args = f.input_types().iter().map(|t| t.oid().to_string()).collect::<Vec<_>>().join(" ");
            out.push((self.function_name_entry(&f.schema, &f.name, &args), f.oid));
        }
        for c in differing(&self.casts, &other.casts) {
            let (from, to) = (c.source.oid(), c.target.oid());
            out.push((
                one("pg_cast_source_target_index", format!("{from}.{to}"), "castsource, casttarget", format!("{from}, {to}")),
                c.oid,
            ));
        }
        for c in differing(&self.collations, &other.collations) {
            let values = format!("{}, {}, {}", c.name, c.encoding, ns(&c.schema));
            let key = format!("{}.{}.{}", c.schema, c.name, c.encoding);
            out.push((one("pg_collation_name_enc_nsp_index", key, "collname, collencoding, collnamespace", values), c.oid));
        }
        for t in differing(&self.event_triggers, &other.event_triggers) {
            out.push((one("pg_event_trigger_evtname_index", t.name.clone(), "evtname", t.name.clone()), t.oid));
        }
        out
    }

    /// The `pg_class` entry of a relation name.
    pub fn class_name_entry(&self, schema: &str, name: &str) -> CatalogName {
        self.name_entry(CLASS_NAME_INDEX, "relname, relnamespace", schema, name)
    }

    /// The `pg_type` entry of a type or row type name.
    pub fn type_name_entry(&self, schema: &str, name: &str) -> CatalogName {
        self.name_entry(TYPE_NAME_INDEX, "typname, typnamespace", schema, name)
    }

    /// The `pg_proc` entry of a function; `args` are the OIDs of its input types.
    fn function_name_entry(&self, schema: &str, name: &str, args: &str) -> CatalogName {
        let ns = self.namespace_oid(schema).unwrap_or(0);
        CatalogName {
            index: "pg_proc_proname_args_nsp_index",
            key: format!("{schema}.{name}({args})"),
            shown: format!("(proname, proargtypes, pronamespace)=({name}, {args}, {ns})"),
        }
    }

    fn name_entry(&self, index: &'static str, columns: &str, schema: &str, name: &str) -> CatalogName {
        let ns = self.namespace_oid(schema).unwrap_or(0);
        CatalogName { index, key: format!("{schema}.{name}"), shown: format!("({columns})=({name}, {ns})") }
    }

    /// The names this catalog has and `before`, an earlier state of it, has not.
    pub fn new_names(&self, before: &Catalog) -> Vec<CatalogName> {
        let old: BTreeSet<(&str, String)> = before.names_unlike(self).into_iter().map(|(n, _)| (n.index, n.key)).collect();
        self.names_unlike(before).into_iter().map(|(n, _)| n).filter(|n| !old.contains(&(n.index, n.key.clone()))).collect()
    }

    /// Those of `names` that `cur` has for an object `base` does not know: another transaction
    /// committed it.
    pub fn taken_since<'a>(names: &'a [CatalogName], base: &Catalog, cur: &Catalog) -> Option<&'a CatalogName> {
        let known: BTreeSet<(&str, String, Oid)> = base.names_unlike(cur).into_iter().map(|(n, o)| (n.index, n.key, o)).collect();
        let new: BTreeSet<(&str, String)> = cur
            .names_unlike(base)
            .into_iter()
            .filter(|(n, o)| !known.contains(&(n.index, n.key.clone(), *o)))
            .map(|(n, _)| (n.index, n.key))
            .collect();
        names.iter().find(|n| new.contains(&(n.index, n.key.clone())))
    }

    /// The existing catalog rows that differ between `before`, an earlier state, and this one.
    pub fn updated_rows(&self, before: &Catalog) -> BTreeSet<CatalogRow> {
        let mut out = BTreeSet::new();
        let mut oid = |o: Oid| {
            out.insert(CatalogRow::Object(o));
        };
        before.schemas.values().filter(|s| self.schemas.get(&s.name) != Some(s)).for_each(|s| oid(s.oid));
        before.extensions.values().filter(|e| self.extensions.get(&e.name) != Some(e)).for_each(|e| oid(e.oid));
        differing(&before.functions, &self.functions).for_each(|f| oid(f.oid));
        differing(&before.types, &self.types).for_each(|t| oid(t.oid));
        differing(&before.roles, &self.roles).for_each(|r| oid(r.oid));
        differing(&before.casts, &self.casts).for_each(|c| oid(c.oid));
        differing(&before.collations, &self.collations).for_each(|c| oid(c.oid));
        differing(&before.statistics, &self.statistics).for_each(|s| oid(s.oid));
        differing(&before.event_triggers, &self.event_triggers).for_each(|t| oid(t.oid));
        for (a, b) in [(self, before), (before, self)] {
            out.extend(not_in(&a.grants, &b.grants).into_iter().filter_map(|g| a.row_of_grant(g)));
            for d in not_in(&a.default_privileges, &b.default_privileges) {
                out.insert(CatalogRow::DefaultPrivileges(d.role.clone(), d.schema.clone(), d.kind));
            }
        }
        out
    }

    /// Whether the object behind `row` is still in the catalog.
    pub fn has_row(&self, row: &CatalogRow) -> bool {
        match row {
            CatalogRow::Object(o) | CatalogRow::Column(o, _) => {
                self.functions.contains_key(o)
                    || self.casts.contains_key(o)
                    || self.collations.contains_key(o)
                    || self.statistics.contains_key(o)
                    || self.event_triggers.contains_key(o)
                    || self.types.values().any(|t| t.oid == *o)
                    || self.schemas.values().any(|s| s.oid == *o)
                    || self.roles.values().any(|r| r.oid == *o)
                    || self.extensions.values().any(|e| e.oid == *o)
                    || self.relation_by_oid(*o).is_some()
            }
            CatalogRow::Database | CatalogRow::Parameter(_) => true,
            CatalogRow::DefaultPrivileges(role, schema, kind) => {
                self.default_privileges.iter().any(|d| (&d.role, &d.schema, d.kind) == (role, schema, *kind))
            }
        }
    }

    /// The unique index entry of the default privileges `row`.
    pub fn default_privileges_name(&self, row: &CatalogRow) -> Option<CatalogName> {
        let CatalogRow::DefaultPrivileges(role, schema, kind) = row else { return None };
        let role = self.role(role).map_or(BOOTSTRAP_ROLE_OID, |r| r.oid);
        let schema = schema.as_deref().and_then(|s| self.namespace_oid(s)).unwrap_or(0);
        Some(CatalogName {
            index: "pg_default_acl_role_nsp_obj_index",
            key: format!("{role}.{schema}.{kind}"),
            shown: format!("(defaclrole, defaclnamespace, defaclobjtype)=({role}, {schema}, {kind})"),
        })
    }

    /// The relation a [`CatalogName::key`] of [`CLASS_NAME_INDEX`] names, among this catalog's schemas.
    pub fn relation_name_of(&self, key: &str) -> Option<QualName> {
        self.schemas.keys().find_map(|s| Some(QualName::new(s, key.strip_prefix(s.as_str())?.strip_prefix('.')?)))
    }
}
