//! Collations made by `CREATE COLLATION` (`pg_collation`). Columns, domains, ranges and index
//! keys refer to them by OID; expressions by qualified name (see `Leaf::Collation`).

use crate::{Catalog, Oid};
use std::sync::Arc;

/// A user collation (`pg_collation` row).
#[derive(Clone, Debug, PartialEq)]
pub struct CollationDef {
    pub oid: Oid,
    pub schema: String,
    pub name: String,
    /// `collprovider`: `c` (libc), `i` (ICU) or `b` (builtin).
    pub provider: char,
    pub deterministic: bool,
    /// `collencoding`: 6 (UTF8), or -1 for any encoding.
    pub encoding: i32,
    /// `collcollate` and `collctype`, of a libc collation.
    pub collate: Option<String>,
    pub ctype: Option<String>,
    /// `colllocale`, of an ICU or builtin collation.
    pub locale: Option<String>,
    /// `collicurules`.
    pub rules: Option<String>,
    /// `collversion`.
    pub version: Option<String>,
}

impl Catalog {
    /// User collations, by OID.
    pub fn collations(&self) -> impl Iterator<Item = &Arc<CollationDef>> {
        self.collations.values()
    }

    pub fn collation_by_oid(&self, oid: Oid) -> Option<&Arc<CollationDef>> {
        self.collations.get(&oid)
    }

    pub fn find_collation(&self, schema: &str, name: &str) -> Option<&Arc<CollationDef>> {
        self.collations.values().find(|c| c.schema == schema && c.name == name)
    }

    /// Adds or replaces (same OID) a collation.
    pub fn put_collation(&mut self, def: CollationDef) {
        self.collations.insert(def.oid, Arc::new(def));
    }

    /// Removes a collation with its comment and owner (what uses it must already be gone).
    pub fn drop_collation(&mut self, oid: Oid) -> Option<Arc<CollationDef>> {
        self.drop_comments(oid);
        self.owners.remove(&oid);
        self.collations.remove(&oid)
    }
}
