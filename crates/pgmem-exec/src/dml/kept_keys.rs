//! The rows of a table by a key that no storage index has: the one of an expression index, or a foreign
//! key's between two types. A statement's referential actions look such keys up for each parent row, so
//! they keep the map from one to the next and add the rows written since (#927).

use super::pad;
use crate::plan::Row;
use pgmem_catalog::{Oid, TableDef};
use pgmem_storage::{RowId, Txn};
use pgmem_types::{GroupKey, SqlResult};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

/// What a map of [`KeptKeys`] has the keys of.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum KeyOf {
    /// A unique index, by table and name: of the rows [`Txn::scan_latest`] has.
    Index(Oid, String),
    /// The rows of table `child` under its foreign key `constraint`, as it compares them with the keys of
    /// `table`: of the rows [`Txn::scan_current`] has.
    Referencing { child: Oid, constraint: Oid, table: Oid },
}

/// The maps of one statement.
#[derive(Debug, Default)]
pub(super) struct KeptKeys(RefCell<HashMap<KeyOf, Rc<RowsByKey>>>);

impl KeptKeys {
    /// The map for `of`, empty until it is [`RowsByKey::refresh`]ed.
    pub fn of(&self, of: KeyOf) -> Rc<RowsByKey> {
        let current = matches!(of, KeyOf::Referencing { .. });
        Rc::clone(self.0.borrow_mut().entry(of).or_insert_with(|| Rc::new(RowsByKey { current, read: RefCell::default() })))
    }
}

#[derive(Debug)]
pub(super) struct RowsByKey {
    /// The rows are the latest committed ones, not those of the snapshot, with the transaction's own.
    current: bool,
    read: RefCell<Read>,
}

/// What was read so far. A row version never changes, so it keeps its key; one that is gone stays listed
/// and is left out when it is looked up.
#[derive(Debug, Default)]
struct Read {
    /// The version of the committed rows. None before the first read.
    version: Option<u64>,
    /// The transaction's own row versions from this id on are not read yet.
    from: RowId,
    ids: HashMap<Vec<GroupKey>, BTreeSet<RowId>>,
}

impl RowsByKey {
    /// Reads the rows written since the last time, and every row if other transactions' changes came in
    /// between. `key` gives the key of a padded row, None for a row without one.
    pub fn refresh(&self, table: &TableDef, txn: &Txn, key: impl Fn(&Row) -> SqlResult<Option<Vec<GroupKey>>>) -> SqlResult<()> {
        let version = if self.current { txn.committed_version(table.oid) } else { txn.latest_version(table.oid) };
        let (again, from) = {
            let read = self.read.borrow();
            (read.version != Some(version), read.from)
        };
        // Before the rows are read. What functions wrote is not among them until it is settled, so it is
        // still to come.
        let next = match (txn.has_side(), again) {
            (false, _) => txn.database().next_row_id(),
            (true, true) => 0,
            (true, false) => from,
        };
        let rows = match (again, self.current) {
            (false, _) => txn.inserted_from(table.oid, from),
            (true, true) => txn.scan_current(table.oid),
            (true, false) => txn.scan_latest(table.oid),
        };
        let mut keyed = Vec::with_capacity(rows.len());
        for (id, mut row) in rows {
            pad(&mut row, table);
            keyed.extend(key(&row)?.map(|k| (k, id)));
        }
        let mut read = self.read.borrow_mut();
        if again {
            read.ids.clear();
        }
        for (k, id) in keyed {
            read.ids.entry(k).or_default().insert(id);
        }
        (read.version, read.from) = (Some(version), next);
        Ok(())
    }

    /// The rows with key `k` that are there now, padded, in heap order.
    pub fn rows(&self, table: &TableDef, txn: &Txn, k: &[GroupKey]) -> Vec<(RowId, Row)> {
        let read = self.read.borrow();
        let row = |id: &RowId| {
            let mut row = if self.current { txn.get_current(table.oid, *id) } else { txn.get_latest(table.oid, *id) }?;
            pad(&mut row, table);
            Some((*id, row))
        };
        read.ids.get(k).into_iter().flatten().filter_map(row).collect()
    }
}
