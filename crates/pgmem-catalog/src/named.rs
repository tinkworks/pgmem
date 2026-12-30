//! The catalog's objects with a schema and a name, which are also looked up otherwise: by OID, by
//! the names of their parts, by what owns them. [`Named`] keeps those lookups together with the
//! objects, so none of them reads every object (#435).

use crate::map::Map;
use crate::{ConstraintKind, Oid, QualName, SequenceDef, TableDef, TypeDef, TypeDefKind, ViewDef};
use std::fmt::{self, Debug};
use std::ops::Deref;
use std::sync::Arc;

/// Something an object is found by. The names are those in the object's own schema.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum By {
    /// The object's OID; for a type also that of its array type.
    Oid(Oid),
    /// The OID of an index of a table, or of the relation of a composite type.
    PartOid(Oid),
    Index(String),
    /// A constraint of a table or domain, NOT NULL included.
    Constraint(String),
    /// The table that owns a sequence.
    Owner(String),
    /// A table with a foreign key to this one.
    References(QualName),
}

pub(crate) trait Object: Clone {
    fn found_by(&self) -> Vec<By>;
}

impl Object for TableDef {
    fn found_by(&self) -> Vec<By> {
        let mut out = vec![By::Oid(self.oid)];
        out.extend(self.indexes.iter().flat_map(|i| [By::PartOid(i.oid), By::Index(i.name.clone())]));
        for c in &self.constraints {
            out.push(By::Constraint(c.name.clone()));
            if let ConstraintKind::ForeignKey { ref_table, .. } = &c.kind {
                out.push(By::References(ref_table.clone()));
            }
        }
        out.extend(self.live_columns().filter(|(_, c)| c.not_null).map(|(_, c)| By::Constraint(self.not_null_name(c))));
        out
    }
}

impl Object for ViewDef {
    fn found_by(&self) -> Vec<By> {
        vec![By::Oid(self.oid)]
    }
}

impl Object for SequenceDef {
    fn found_by(&self) -> Vec<By> {
        let owner = self.owned_by.iter().map(|(table, _)| By::Owner(table.clone()));
        owner.chain([By::Oid(self.oid)]).collect()
    }
}

impl Object for TypeDef {
    fn found_by(&self) -> Vec<By> {
        let mut out = vec![By::Oid(self.oid), By::Oid(self.array_oid)];
        match &self.kind {
            TypeDefKind::Composite { relid, .. } => out.push(By::PartOid(*relid)),
            TypeDefKind::Domain { not_null, checks, .. } => {
                out.extend(checks.iter().map(|c| &c.name).chain(not_null).map(|name| By::Constraint(name.clone())));
            }
            _ => {}
        }
        out
    }
}

/// Objects by schema and name. It reads as a [`Map`]; what changes it keeps the other lookups.
#[derive(Clone)]
pub(crate) struct Named<T> {
    objects: Map<QualName, Arc<T>>,
    /// What each object is found by, with its key in `objects`.
    lookup: Map<(By, QualName), ()>,
}

impl<T> Default for Named<T> {
    fn default() -> Named<T> {
        Named { objects: Map::default(), lookup: Map::default() }
    }
}

impl<T: Debug> Debug for Named<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.objects.fmt(f)
    }
}

impl<T> Deref for Named<T> {
    type Target = Map<QualName, Arc<T>>;

    fn deref(&self) -> &Map<QualName, Arc<T>> {
        &self.objects
    }
}

impl<T: Object> Named<T> {
    pub fn insert(&mut self, key: QualName, object: Arc<T>) -> Option<Arc<T>> {
        let found_by = object.found_by();
        let old = self.objects.insert(key.clone(), object);
        // Most changes of an object keep nearly all it is found by.
        for by in old.iter().flat_map(|o| o.found_by()).filter(|by| !found_by.contains(by)) {
            self.lookup.remove(&(by, key.clone()));
        }
        for by in found_by {
            let entry = (by, key.clone());
            if !self.lookup.contains_key(&entry) {
                self.lookup.insert(entry, ());
            }
        }
        old
    }

    pub fn remove(&mut self, key: &QualName) -> Option<Arc<T>> {
        let old = self.objects.remove(key)?;
        for by in old.found_by() {
            self.lookup.remove(&(by, key.clone()));
        }
        Some(old)
    }

    /// Puts `object` in the place of the one at `old`, under a key that may be another.
    pub fn replace(&mut self, old: &QualName, key: QualName, object: T) -> Option<Arc<T>> {
        let removed = if *old == key { None } else { self.remove(old) };
        let replaced = self.insert(key, Arc::new(object));
        removed.or(replaced)
    }

    /// The objects found by `by`, in the order of their names, from `schema` on.
    fn found_from<'a>(&'a self, by: By, schema: &str) -> impl Iterator<Item = (&'a QualName, &'a Arc<T>)> + use<'a, T> {
        let start = (by, QualName::new(schema, ""));
        let entries = self.lookup.starting_at(&start);
        let by = start.0;
        entries.take_while(move |((b, _), ())| *b == by).filter_map(|((_, key), ())| Some((key, self.objects.get(key)?)))
    }

    /// The first object with this OID.
    pub fn by_oid(&self, oid: Oid) -> Option<&Arc<T>> {
        self.found_from(By::Oid(oid), "").next().map(|(_, o)| o)
    }

    /// The first object that has a part with this OID.
    pub fn by_part_oid(&self, oid: Oid) -> Option<&Arc<T>> {
        self.found_from(By::PartOid(oid), "").next().map(|(_, o)| o)
    }

    /// The objects in `schema` found by `by`.
    pub fn in_schema<'a>(&'a self, by: By, schema: &'a str) -> impl Iterator<Item = &'a Arc<T>> {
        self.found_from(by, schema).take_while(move |(k, _)| k.schema == schema).map(|(_, o)| o)
    }

    /// The objects with a reference to `name`.
    pub fn referring_to(&self, name: &QualName) -> impl Iterator<Item = &Arc<T>> {
        self.found_from(By::References(name.clone()), "").map(|(_, o)| o)
    }
}

impl<T: Object> FromIterator<(QualName, Arc<T>)> for Named<T> {
    fn from_iter<I: IntoIterator<Item = (QualName, Arc<T>)>>(objects: I) -> Named<T> {
        let mut named = Named::default();
        for (key, object) in objects {
            named.insert(key, object);
        }
        named
    }
}

/// The names of array types by the OID of the object that owns them, and the owners by name.
#[derive(Clone, Debug, Default)]
pub(crate) struct ArrayNames {
    names: Map<Oid, String>,
    owners: Map<(String, Oid), ()>,
}

impl Deref for ArrayNames {
    type Target = Map<Oid, String>;

    fn deref(&self) -> &Map<Oid, String> {
        &self.names
    }
}

impl ArrayNames {
    pub fn insert(&mut self, owner: Oid, name: String) -> Option<String> {
        let old = self.remove(&owner);
        self.owners.insert((name.clone(), owner), ());
        self.names.insert(owner, name);
        old
    }

    pub fn remove(&mut self, owner: &Oid) -> Option<String> {
        let old = self.names.remove(owner)?;
        let entry = (old, *owner);
        self.owners.remove(&entry);
        Some(entry.0)
    }

    /// The owners of the array types of this name, in any schema.
    pub fn owners_of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Oid> + 'a {
        self.owners.starting_at(&(name.to_owned(), 0)).map(|(entry, ())| entry).take_while(move |(n, _)| n == name).map(|(_, o)| *o)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgmem_types::Type;

    fn sequence(schema: &str, name: &str, oid: Oid, owner: Option<&str>) -> SequenceDef {
        let mut s = SequenceDef::new(schema, name, Type::Int8);
        (s.oid, s.owned_by) = (oid, owner.map(|t| (t.to_owned(), "id".to_owned())));
        s
    }

    fn key(s: &SequenceDef) -> QualName {
        QualName::new(&s.schema, &s.name)
    }

    fn owned(named: &Named<SequenceDef>, schema: &str, table: &str) -> Vec<String> {
        named.in_schema(By::Owner(table.to_owned()), schema).map(|s| s.name.clone()).collect()
    }

    #[test]
    fn an_object_is_found_by_what_it_has_now() {
        let mut named = Named::default();
        for s in [sequence("a", "s1", 1, Some("t")), sequence("a", "s2", 2, Some("t")), sequence("b", "s1", 3, Some("t"))] {
            named.insert(key(&s), Arc::new(s));
        }
        assert_eq!((owned(&named, "a", "t"), owned(&named, "b", "t")), (vec!["s1".into(), "s2".into()], vec!["s1".into()]));
        let copy = named.clone();
        // Another owner, another name, gone.
        let s = sequence("a", "s1", 1, Some("u"));
        named.replace(&key(&s), key(&s), s.clone());
        let s = sequence("a", "s3", 2, None);
        assert_eq!(named.replace(&QualName::new("a", "s2"), key(&s), s.clone()).map(|s| s.oid), Some(2));
        assert_eq!(named.remove(&QualName::new("b", "s1")).map(|s| s.oid), Some(3));
        assert_eq!((owned(&named, "a", "t"), owned(&named, "a", "u")), (Vec::<String>::new(), vec!["s1".into()]));
        assert_eq!(named.by_oid(2).map(|s| s.name.as_str()), Some("s3"));
        assert!(named.by_oid(3).is_none());
        assert_eq!(named.lookup.len(), 3, "nothing is left of what was replaced");
        // The copy is as it was.
        assert_eq!((owned(&copy, "a", "t").len(), copy.by_oid(3).is_some()), (2, true));
    }

    #[test]
    fn array_names_are_found_by_name() {
        let mut names = ArrayNames::default();
        names.insert(1, "_a".into());
        names.insert(2, "_a".into());
        names.insert(3, "_ab".into());
        assert_eq!(names.owners_of("_a").collect::<Vec<_>>(), [1, 2]);
        assert_eq!(names.insert(1, "_b".into()), Some("_a".into()));
        assert_eq!(names.remove(&3), Some("_ab".into()));
        assert_eq!(names.owners_of("_a").collect::<Vec<_>>(), [2]);
        assert_eq!((names.owners_of("_b").count(), names.owners_of("_ab").count(), names.len()), (1, 0, 2));
    }
}
