//! The catalog relations one query reads, computed once for that query.
//!
//! A query that joins `pg_class` to itself, or has a correlated subquery over `pg_depend`, reads
//! the same relation many times. Its rows are a function of the transaction's catalog and the
//! session ([`super::Def::fixed`]), and neither can change while the query runs: the cache lives
//! in the query's [`EvalCtx`], which borrows both, so a statement that changes either needs the
//! context (and the cache with it) gone first. Nothing outlives the query, and nothing is shared
//! between queries, transactions or sessions. A statement in a function body, or a function with
//! settings of its own, runs in a context, and so a cache, of its own.

use crate::eval::EvalCtx;
use crate::join::{KeyClass, key_of};
use crate::plan::{Row, VirtualRows};
use pgmem_types::SqlResult;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// The relations a query has read so far, and those it has read some rows of by OID.
#[derive(Default)]
pub struct CatalogCache(RefCell<Vec<(VirtualRows, Rc<Relation>)>>, RefCell<Vec<(VirtualRows, usize)>>);

/// The lookups by OID a query makes in one relation before it makes the whole of it. A query names
/// a few objects; one that asks more often asks for each row of an enclosing query.
pub(crate) const LOOKUPS_BY_OID: usize = 8;

impl CatalogCache {
    /// Whether the query may make rows of `source` by OID ([`VirtualRows::keyed`]) instead of
    /// all of them: [`LOOKUPS_BY_OID`] times. Later ones (a correlated subquery's, for each row of
    /// the enclosing query) read the whole relation, made once, through an index.
    pub fn by_oid(&self, source: VirtualRows) -> bool {
        if source.keyed.is_none() || self.0.borrow().iter().any(|(s, _)| *s == source) {
            return false;
        }
        let mut made = self.1.borrow_mut();
        match made.iter_mut().find(|(s, _)| *s == source) {
            Some((_, n)) if *n == LOOKUPS_BY_OID => return false,
            Some((_, n)) => *n += 1,
            None => made.push((source, 1)),
        }
        true
    }

    /// The rows of `source`, which must be fixed.
    pub fn relation(&self, source: VirtualRows, ctx: &EvalCtx) -> SqlResult<Rc<Relation>> {
        if let Some((_, r)) = self.0.borrow().iter().find(|(s, _)| *s == source) {
            return Ok(Rc::clone(r));
        }
        let relation = Rc::new(Relation { rows: source.compute(ctx)?, indexes: RefCell::default() });
        self.0.borrow_mut().push((source, Rc::clone(&relation)));
        Ok(relation)
    }
}

/// A relation's rows with the hash indexes lookups have asked for.
pub struct Relation {
    pub rows: Vec<Row>,
    indexes: RefCell<HashMap<usize, Option<Rc<Index>>>>,
}

impl Relation {
    /// The index on column `col`; None when its values are not of one hashable kind.
    pub fn index(&self, col: usize) -> Option<Rc<Index>> {
        self.indexes.borrow_mut().entry(col).or_insert_with(|| Index::build(self.rows.iter().map(|r| r.get(col))).map(Rc::new)).clone()
    }
}

/// Row numbers by the hash of a key, in row order. Two keys may share a hash, so a lookup's rows
/// still have to be compared.
pub struct Index {
    class: Option<KeyClass>,
    rows: HashMap<u64, Vec<usize>>,
}

impl Index {
    /// Indexes one value per row; None when a value has no hash that agrees with `=`, or the
    /// values are of kinds that `=` may compare but that hash differently.
    pub fn build<'v>(values: impl Iterator<Item = Option<&'v pgmem_types::Value>>) -> Option<Index> {
        let mut index = Index { class: None, rows: HashMap::new() };
        for (i, v) in values.enumerate() {
            let v = v?;
            // `=` is never true for NULL.
            if v.is_null() {
                continue;
            }
            let (class, hash) = key_of(v)?;
            if *index.class.get_or_insert(class) != class {
                return None;
            }
            index.rows.entry(hash).or_default().push(i);
        }
        Some(index)
    }

    /// The rows whose key may equal `v`; None when the index cannot tell.
    pub fn get(&self, v: &pgmem_types::Value) -> Option<&[usize]> {
        if v.is_null() || self.class.is_none() {
            return Some(&[]);
        }
        let (class, hash) = key_of(v)?;
        (self.class == Some(class)).then(|| self.rows.get(&hash).map_or(&[][..], Vec::as_slice))
    }

    /// How many different keys there are.
    pub fn distinct(&self) -> usize {
        self.rows.len()
    }
}
