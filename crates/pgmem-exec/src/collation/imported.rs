//! The collations `initdb` imports from the machine's libc and ICU
//! (`pg_import_system_collations`), as in the `postgres:18` image.

use pgmem_catalog::Oid;
use std::collections::HashMap;
use std::sync::LazyLock;

/// OID, `collname`, `collcollate` (libc only) and `collversion`; see `scripts/record-catalog.sh`.
const DATA: &str = include_str!("../catalog_views/pg_collation.tsv");

#[derive(Debug)]
pub(crate) struct Imported {
    pub oid: Oid,
    pub name: &'static str,
    /// `collcollate` and `collctype`, of a libc collation.
    pub libc: Option<&'static str>,
    pub version: Option<&'static str>,
}

impl Imported {
    /// `colllocale`, of an ICU collation.
    pub(crate) fn icu(&self) -> Option<&'static str> {
        self.name.strip_suffix("-x-icu")
    }

    /// Whether text sorts by a language's rules, not bytewise.
    pub(crate) fn is_linguistic(&self) -> bool {
        !self.libc.is_some_and(|l| l.starts_with("C."))
    }
}

/// By OID.
static ALL: LazyLock<Vec<Imported>> = LazyLock::new(|| {
    let row = |line: &'static str| {
        let mut fields = line.split('\t');
        let oid = fields.next()?.parse().ok()?;
        let name = fields.next()?;
        let mut optional = || fields.next().filter(|f| !f.is_empty());
        Some(Imported { oid, name, libc: optional(), version: optional() })
    };
    DATA.lines().filter_map(row).collect()
});

static BY_NAME: LazyLock<HashMap<&'static str, Oid>> = LazyLock::new(|| ALL.iter().map(|c| (c.name, c.oid)).collect());

pub(crate) fn all() -> &'static [Imported] {
    &ALL
}

pub(crate) fn find(name: &str) -> Option<Oid> {
    BY_NAME.get(name).copied()
}

/// The place of the collation in [`all`].
pub(crate) fn position(oid: Oid) -> Option<usize> {
    ALL.binary_search_by_key(&oid, |c| c.oid).ok()
}

pub(crate) fn by_oid(oid: Oid) -> Option<&'static Imported> {
    position(oid).and_then(|i| ALL.get(i))
}

#[cfg(test)]
mod tests {
    use super::{DATA, all, by_oid, find};

    #[test]
    fn every_line_is_read_in_oid_order() {
        assert_eq!(all().len(), DATA.lines().count());
        assert!(all().is_sorted_by(|a, b| a.oid < b.oid));
        assert!(all().iter().all(|c| c.libc.is_some() != c.icu().is_some()));
        for c in all() {
            assert_eq!(find(c.name), Some(c.oid));
            assert_eq!(by_oid(c.oid).map(|c| c.name), Some(c.name));
        }
    }
}
