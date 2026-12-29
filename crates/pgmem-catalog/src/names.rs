//! What a statement's catalog changes insert into and update in Postgres' system catalogs: the
//! names the unique indexes there keep apart, and the rows two transactions cannot both update.
//! Another open transaction that has one of them makes the statement wait.

use crate::map::{Map, unlike};
use crate::merge::{extension_functions, extension_type_names};
use crate::{Catalog, Constraint, ConstraintKind, Grant, GrantObject, Oid, QualName, TableDef, TypeDef, TypeDefKind, ViewDef};
use std::collections::BTreeSet;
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
    /// A function, type, schema, role, ..., or a relation as far as its grants go and what
    /// [`Catalog::updated_relations`] lists.
    Object(Oid),
    /// What other catalogs hold of a type: the labels of an enum, the attributes of a composite type, the
    /// constraints of a domain. A change of these leaves the type's own row alone.
    TypeParts(Oid),
    /// The grants on a column.
    Column(Oid, i16),
    Database,
    Parameter(String),
    /// Default privileges by role, schema and kind of object.
    DefaultPrivileges(String, Option<String>, char),
}

/// The entries of `map` that `other` does not have or has otherwise.
fn differing<'a, K: Ord, V: PartialEq>(map: &'a Map<K, Arc<V>>, other: &'a Map<K, Arc<V>>) -> impl Iterator<Item = &'a V> {
    unlike(map, other, |a, b| Arc::ptr_eq(a, b) || a == b).map(|(_, v)| &**v)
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
        for (k, e) in unlike(&self.extensions, &other.extensions, PartialEq::eq) {
            out.push((one("pg_extension_name_index", k.clone(), "extname", k.clone()), e.oid));
            out.extend(extension_type_names(k).map(|n| (self.type_name_entry(&e.schema, &n), e.oid)));
            out.extend(extension_functions(k).map(|(_, n, args)| (self.function_name_entry(&e.schema, n, args), e.oid)));
        }
        for r in differing(&self.roles, &other.roles) {
            out.push((one("pg_authid_rolname_index", r.name.clone(), "rolname", r.name.clone()), r.oid));
        }
        for (k, s) in unlike(&self.schemas, &other.schemas, PartialEq::eq) {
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
        unlike(&before.schemas, &self.schemas, PartialEq::eq).for_each(|(_, s)| oid(s.oid));
        unlike(&before.extensions, &self.extensions, PartialEq::eq).for_each(|(_, e)| oid(e.oid));
        differing(&before.functions, &self.functions).for_each(|f| oid(f.oid));
        differing(&before.types, &self.types).filter(|t| !self.has_type_row(t)).for_each(|t| oid(t.oid));
        differing(&before.roles, &self.roles).for_each(|r| oid(r.oid));
        differing(&before.casts, &self.casts).for_each(|c| oid(c.oid));
        differing(&before.collations, &self.collations).for_each(|c| oid(c.oid));
        differing(&before.statistics, &self.statistics).for_each(|s| oid(s.oid));
        differing(&before.event_triggers, &self.event_triggers).for_each(|t| oid(t.oid));
        out.extend(differing(&before.types, &self.types).map(|t| CatalogRow::TypeParts(t.oid)));
        let owned = unlike(&before.owners, &self.owners, PartialEq::eq).map(|(oid, _)| *oid);
        out.extend(owned.filter(|oid| self.owners.contains_key(oid)).map(CatalogRow::Object));
        for (a, b) in [(self, before), (before, self)] {
            out.extend(not_in(&a.grants, &b.grants).into_iter().filter_map(|g| a.row_of_grant(g)));
            for d in not_in(&a.default_privileges, &b.default_privileges) {
                out.insert(CatalogRow::DefaultPrivileges(d.role.clone(), d.schema.clone(), d.kind));
            }
        }
        out.extend(self.updated_relations(before).into_iter().map(CatalogRow::Object));
        for t in self.tables_unlike(before) {
            let columns = before.table_by_oid(t.oid).into_iter().flat_map(|old| old.columns.iter().zip(&t.columns).zip(1..));
            let updated = columns.filter(|((old, new), _)| old.stattarget != new.stattarget);
            out.extend(updated.map(|(_, attnum)| CatalogRow::Column(t.oid, attnum)));
        }
        out
    }

    /// Whether the `pg_type` row of `before`, a type of an earlier state, is as it was.
    fn has_type_row(&self, before: &TypeDef) -> bool {
        let Some(now) = self.types.by_oid(before.oid).filter(|t| t.oid == before.oid) else { return false };
        let domain = |t: &TypeDef| match &t.kind {
            TypeDefKind::Domain { default, typdefault, not_null, .. } => Some((default.clone(), typdefault.clone(), not_null.is_some())),
            _ => None,
        };
        (&now.schema, &now.name, domain(now)) == (&before.schema, &before.name, domain(before))
    }

    /// The relations of `before` whose `pg_class` row is gone or another. `GRANT` updates it too, under a lock
    /// that few statements conflict with, and `GRANT ... ON ALL TABLES IN SCHEMA` without one.
    fn updated_relations(&self, before: &Catalog) -> BTreeSet<Oid> {
        let mut out = BTreeSet::new();
        for old in before.tables_unlike(self) {
            let row = |t: &TableDef| {
                let checks = t.constraints.iter().filter(|c| c.contype() == 'c').count();
                let settings = (t.reloptions.clone(), t.of_type, t.unlogged, t.replident);
                (t.qualified(), t.columns.len(), checks, settings)
            };
            if self.table_by_oid(old.oid).is_none_or(|t| row(t) != row(old)) {
                out.insert(old.oid);
            }
        }
        for old in differing(&before.views, &self.views) {
            let row = |v: &ViewDef| (v.schema.clone(), v.name.clone(), v.columns.len(), v.reloptions.clone());
            if self.views.by_oid(old.oid).is_none_or(|v| row(v) != row(old)) {
                out.insert(old.oid);
            }
        }
        for old in differing(&before.sequences, &self.sequences) {
            if self.sequences.get(&QualName::new(&old.schema, &old.name)).is_none_or(|s| s.oid != old.oid) {
                out.insert(old.oid);
            }
        }
        for (a, b) in [(self, before), (before, self)] {
            out.extend(unlike(&a.row_security, &b.row_security, PartialEq::eq).map(|(oid, _)| *oid));
            let bounds = unlike(&a.partition_bounds, &b.partition_bounds, PartialEq::eq).map(|(oid, _)| *oid);
            out.extend(bounds.filter(|oid| before.table_by_oid(*oid).is_some()));
        }
        // `relhastriggers` and `relhassubclass`, which only a first trigger or child changes.
        let mut triggers: BTreeSet<Oid> = differing(&self.triggers, &before.triggers).map(|t| t.table).collect();
        for t in self.tables_unlike(before) {
            let old = before.table_by_oid(t.oid);
            let is_new = |c: &&Constraint| old.is_none_or(|o| o.constraints.iter().all(|b| b.oid != c.oid));
            for c in t.constraints.iter().filter(is_new) {
                if let ConstraintKind::ForeignKey { ref_table, .. } = &c.kind {
                    triggers.insert(t.oid);
                    if let Some(referenced) = self.table_q(ref_table) {
                        triggers.insert(referenced.oid);
                        triggers.extend(self.partition_descendants(referenced.oid).iter().map(|p| p.oid));
                    }
                }
            }
        }
        out.extend(triggers.into_iter().filter(|t| before.table_by_oid(*t).is_some() && !before.has_triggers(*t)));
        out.extend(self.new_parents(before).into_iter().filter(|t| before.table_by_oid(*t).is_some()));
        out
    }

    /// Whether the table has triggers, those of foreign keys to or from it included.
    fn has_triggers(&self, table: Oid) -> bool {
        let Some(t) = self.table_by_oid(table) else { return false };
        let refers = |t: &TableDef| t.constraints.iter().any(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. }));
        let above = self.partition_ancestors(table).into_iter().filter_map(|a| self.table_by_oid(a));
        refers(t)
            || self.triggers.values().any(|g| g.table == table)
            || std::iter::once(t).chain(above).any(|t| self.tables_referring_to(&t.qualified()).next().is_some())
    }

    /// The tables that `other` does not have or has otherwise. What both share is not looked at.
    pub fn tables_unlike<'a>(&'a self, other: &'a Catalog) -> impl Iterator<Item = &'a TableDef> {
        differing(&self.tables, &other.tables)
    }

    /// As [`Catalog::tables_unlike`], for types.
    pub fn types_unlike<'a>(&'a self, other: &'a Catalog) -> impl Iterator<Item = &'a TypeDef> {
        differing(&self.types, &other.types)
    }

    /// Whether the object behind `row` is still in the catalog.
    pub fn has_row(&self, row: &CatalogRow) -> bool {
        match row {
            CatalogRow::Object(o) | CatalogRow::Column(o, _) | CatalogRow::TypeParts(o) => {
                self.functions.contains_key(o)
                    || self.casts.contains_key(o)
                    || self.collations.contains_key(o)
                    || self.statistics.contains_key(o)
                    || self.event_triggers.contains_key(o)
                    || self.types.by_oid(*o).is_some_and(|t| t.oid == *o)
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
