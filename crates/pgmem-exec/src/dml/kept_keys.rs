//! The rows of a table by a key that no storage index has: the one of an expression index, or a foreign
//! key's between two types. A statement's referential actions look such keys up for each parent row, so
//! they keep the map from one to the next and add the rows written since (#927).

use super::pad;
use crate::plan::Row;
use pgmem_catalog::{Oid, TableDef};
use pgmem_storage::{DbState, RowId, Txn};
use pgmem_types::{GroupKey, SqlResult};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;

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
    /// The committed rows that were read. None before the first read. They are looked up in it too: in a newer
    /// state, a listed version that another transaction replaced since would be missing, and its new version
    /// is not listed.
    state: Option<Arc<DbState>>,
    /// The transaction's own row versions from this id on are not read yet.
    from: RowId,
    ids: HashMap<Vec<GroupKey>, BTreeSet<RowId>>,
}

impl RowsByKey {
    /// Reads the rows written since the last time, and every row if other transactions' changes came in
    /// between. `key` gives the key of a padded row, None for a row without one.
    pub fn refresh(&self, table: &TableDef, txn: &Txn, key: impl Fn(&Row) -> SqlResult<Option<Vec<GroupKey>>>) -> SqlResult<()> {
        let state = if self.current { txn.database().current() } else { txn.snapshot_state() };
        let (again, from) = {
            let read = self.read.borrow();
            (read.state.as_ref().is_none_or(|s| s.version_of(table.oid) != state.version_of(table.oid)), read.from)
        };
        // Before the rows are read. An id above the transaction's last row may be reserved for a version that
        // is not stored yet, such as the one being checked. What functions wrote is not among the rows until
        // it is settled, so it is still to come.
        let next = match (txn.has_side(), again) {
            (false, _) => txn.last_inserted(table.oid).map_or(0, |last| last + 1),
            (true, true) => 0,
            (true, false) => from,
        };
        let rows = if again { txn.scan_in(&state, table.oid) } else { txn.inserted_from(table.oid, from) };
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
        (read.state, read.from) = (Some(state), next);
        Ok(())
    }

    /// The rows with key `k`, padded, in heap order: those of the last [`RowsByKey::refresh`] that this
    /// transaction has not replaced or deleted since.
    pub fn rows(&self, table: &TableDef, txn: &Txn, k: &[GroupKey]) -> Vec<(RowId, Row)> {
        let read = self.read.borrow();
        let Some(state) = &read.state else { return Vec::new() };
        let row = |id: &RowId| {
            let mut row = txn.get_in(state, table.oid, *id)?;
            pad(&mut row, table);
            Some((*id, row))
        };
        read.ids.get(k).into_iter().flatten().filter_map(row).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgmem_storage::{Database, Isolation};
    use pgmem_types::{Value, row_key};

    /// A row that another transaction replaces while the map is read is found in the version that was read
    /// (#927): its lock then says that it is no longer current, and the action looks again.
    #[test]
    fn a_row_replaced_while_the_map_is_read_is_found_in_its_old_version() {
        let db = Arc::new(Database::new());
        let mut setup = db.begin(Isolation::ReadCommitted);
        let table = TableDef { oid: setup.catalog_mut().alloc_oid(), ..TableDef::empty("public", "t") };
        setup.catalog_mut().create_table(table.clone()).expect("table");
        let old = setup.insert(table.oid, vec![Value::Int4(1)]);
        setup.commit().expect("setup");

        let by_key = KeptKeys::default().of(KeyOf::Referencing { child: table.oid, constraint: 1, table: 2 });
        let txn = db.begin(Isolation::ReadCommitted);
        let key = |row: &Row| Ok(Some(row_key(row, &[])));
        let replaced = std::cell::Cell::new(None);
        by_key
            .refresh(&table, &txn, |row| {
                let mut other = db.begin(Isolation::ReadCommitted);
                other.delete(table.oid, old);
                replaced.set(Some(other.insert(table.oid, row.clone())));
                other.commit()?;
                key(row)
            })
            .expect("first look");
        let found = || by_key.rows(&table, &txn, &row_key(&[Value::Int4(1)], &[])).into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(found(), [old]);
        by_key.refresh(&table, &txn, key).expect("second look");
        assert_eq!(Some(found()), replaced.get().map(|id| vec![id]));
    }
}
