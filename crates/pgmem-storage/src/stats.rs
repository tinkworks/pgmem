//! What `pg_stat_xact_all_tables` and `pg_stat_all_tables` count: the scans of a relation and the rows
//! inserted, updated and deleted. A transaction counts for itself ([`XactStats`]) and adds its counts to
//! the database's ([`TableStats`]) when it ends, whether it commits or not, as Postgres does. (Postgres
//! may be up to a second late with that; pgmem never is.)

use pgmem_catalog::Oid;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Rows a transaction or subtransaction inserted, updated and deleted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowCounts {
    pub inserted: i64,
    pub updated: i64,
    pub deleted: i64,
}

impl RowCounts {
    fn add(&mut self, other: RowCounts) {
        self.inserted += other.inserted;
        self.updated += other.updated;
        self.deleted += other.deleted;
    }

    fn total(self) -> i64 {
        self.inserted + self.updated + self.deleted
    }
}

/// The scans of one relation. A table counts its sequential scans and the rows index scans fetched from
/// it, an index the scans through it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanCounts {
    pub scans: i64,
    /// Rows the sequential scans read.
    pub read: i64,
    /// Rows index scans fetched.
    pub fetched: i64,
}

/// The row counts of one subtransaction level (`PgStat_TableXactStatus`).
#[derive(Clone, Copy, Debug)]
struct Level {
    depth: usize,
    rows: RowCounts,
    /// The counts from before the first `TRUNCATE` at this level, which starts them again; they are
    /// back when the level is rolled back.
    truncated: Option<RowCounts>,
}

impl Level {
    fn aborted(self) -> RowCounts {
        self.truncated.unwrap_or(self.rows)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Counts {
    scans: ScanCounts,
    /// Those of rolled back subtransactions: they count too.
    aborted: RowCounts,
    /// By ascending depth.
    levels: Vec<Level>,
}

impl Counts {
    fn level(&mut self, depth: usize) -> &mut Level {
        // An outer level is written only once the inner ones are gone.
        let at = self.levels.iter().position(|l| l.depth >= depth).unwrap_or_else(|| {
            self.levels.push(Level { depth, rows: RowCounts::default(), truncated: None });
            self.levels.len() - 1
        });
        &mut self.levels[at]
    }

    fn rows(&self) -> RowCounts {
        let mut all = self.aborted;
        self.levels.iter().for_each(|l| all.add(l.rows));
        all
    }

    fn roll_back(&mut self, depth: usize) {
        while let Some(level) = self.levels.pop_if(|l| l.depth > depth) {
            self.aborted.add(level.aborted());
        }
    }

    /// The transaction ended: all row changes, and how many of them were not rolled back.
    fn end(&mut self, committed: bool) -> (RowCounts, i64) {
        if committed {
            self.release(0);
        } else {
            self.levels.drain(..).for_each(|l| self.aborted.add(l.aborted()));
        }
        let rows = self.rows();
        (rows, rows.total() - self.aborted.total())
    }

    /// The levels deeper than `depth` become part of it (`AtEOSubXact_PgStat_Relations`).
    fn release(&mut self, depth: usize) {
        while let Some(inner) = self.levels.pop_if(|l| l.depth > depth) {
            let outer = self.level(depth);
            if inner.truncated.is_some() {
                outer.truncated.get_or_insert(outer.rows);
                outer.rows = inner.rows;
            } else {
                outer.rows.add(inner.rows);
            }
        }
    }
}

/// The counts of a running transaction, by the OID of the table or index.
#[derive(Debug, Default)]
pub(crate) struct XactStats {
    relations: HashMap<Oid, Counts>,
    /// The counts before the running statement of the relations it counted on, to take them back when
    /// it runs again.
    before: StatementStats,
    /// The time of its latest statement, or of its end.
    pub(crate) now: i64,
}

/// See [`XactStats::before`].
pub(crate) type StatementStats = Option<HashMap<Oid, Option<Counts>>>;

impl XactStats {
    fn of(&mut self, relation: Oid) -> &mut Counts {
        if let Some(before) = &mut self.before {
            before.entry(relation).or_insert_with(|| self.relations.get(&relation).cloned());
        }
        self.relations.entry(relation).or_default()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.relations.is_empty()
    }

    pub(crate) fn scanned(&mut self, relation: Oid, counts: ScanCounts) {
        let s = &mut self.of(relation).scans;
        s.scans += counts.scans;
        s.read += counts.read;
        s.fetched += counts.fetched;
    }

    pub(crate) fn wrote(&mut self, table: Oid, depth: usize, rows: RowCounts) {
        self.of(table).level(depth).rows.add(rows);
    }

    pub(crate) fn truncated(&mut self, table: Oid, depth: usize) {
        let level = self.of(table).level(depth);
        level.truncated.get_or_insert(level.rows);
        level.rows = RowCounts::default();
    }

    pub(crate) fn roll_back(&mut self, depth: usize) {
        self.relations.values_mut().for_each(|c| c.roll_back(depth));
    }

    pub(crate) fn release(&mut self, depth: usize) {
        self.relations.values_mut().for_each(|c| c.release(depth));
    }

    /// Starts recording what a statement counts, or stops with `None`; returns the record so far.
    pub(crate) fn record(&mut self, record: StatementStats) -> StatementStats {
        std::mem::replace(&mut self.before, record)
    }

    /// Takes back what was counted since [`XactStats::record`], which goes on.
    pub(crate) fn undo(&mut self) {
        for (relation, counts) in self.before.iter_mut().flat_map(HashMap::drain) {
            match counts {
                Some(c) => self.relations.insert(relation, c),
                None => self.relations.remove(&relation),
            };
        }
    }

    /// Ends the record of a function's statement: what it counted is part of the calling statement's.
    pub(crate) fn end_nested(&mut self, outer: StatementStats) {
        let inner = self.record(outer);
        if let (Some(outer), Some(inner)) = (&mut self.before, inner) {
            for (relation, counts) in inner {
                outer.entry(relation).or_insert(counts);
            }
        }
    }

    pub(crate) fn get(&self, relation: Oid) -> (ScanCounts, RowCounts) {
        self.relations.get(&relation).map(|c| (c.scans, c.rows())).unwrap_or_default()
    }
}

/// The counts of ended transactions for one table or index.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RelationStats {
    pub scans: ScanCounts,
    /// When the transaction that scanned it last ended.
    pub last_scan: Option<i64>,
    pub rows: RowCounts,
    /// Row changes since the last `ANALYZE` that were not rolled back.
    pub changed_since_analyze: i64,
    pub inserted_since_vacuum: i64,
    pub last_vacuum: Option<i64>,
    pub vacuum_count: i64,
    pub last_analyze: Option<i64>,
    pub analyze_count: i64,
}

/// The counts of a database's ended transactions, by the OID of the table or index.
#[derive(Debug, Default)]
pub struct TableStats(Mutex<HashMap<Oid, RelationStats>>);

impl TableStats {
    fn stats(&self) -> MutexGuard<'_, HashMap<Oid, RelationStats>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds the counts of a transaction that ended, for the relations that `exists` knows.
    pub(crate) fn add(&self, ended: &mut XactStats, committed: bool, exists: impl Fn(Oid) -> bool) {
        let mut stats = self.stats();
        for (relation, mut counts) in ended.relations.drain().filter(|(r, _)| exists(*r)) {
            let s = stats.entry(relation).or_default();
            if counts.scans.scans > 0 {
                s.last_scan = Some(ended.now);
            }
            s.scans.scans += counts.scans.scans;
            s.scans.read += counts.scans.read;
            s.scans.fetched += counts.scans.fetched;
            let (rows, kept) = counts.end(committed);
            s.rows.add(rows);
            s.changed_since_analyze += kept;
            s.inserted_since_vacuum += rows.inserted;
        }
    }

    /// Forgets dropped relations.
    pub(crate) fn forget(&self, dropped: &HashSet<Oid>) {
        self.stats().retain(|r, _| !dropped.contains(r));
    }

    /// `VACUUM` of `table` ended at `now`.
    pub fn vacuumed(&self, table: Oid, now: i64) {
        let mut stats = self.stats();
        let s = stats.entry(table).or_default();
        s.last_vacuum = Some(now);
        s.vacuum_count += 1;
        s.inserted_since_vacuum = 0;
    }

    /// `ANALYZE` of `table` ended at `now`.
    pub fn analyzed(&self, table: Oid, now: i64) {
        let mut stats = self.stats();
        let s = stats.entry(table).or_default();
        s.last_analyze = Some(now);
        s.analyze_count += 1;
        s.changed_since_analyze = 0;
    }

    pub fn get(&self, relation: Oid) -> RelationStats {
        self.stats().get(&relation).copied().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Oid = 20_000;

    fn inserted(n: i64) -> RowCounts {
        RowCounts { inserted: n, ..RowCounts::default() }
    }

    #[test]
    fn a_truncate_starts_the_row_counts_again_until_it_is_rolled_back() {
        let mut x = XactStats::default();
        x.wrote(T, 0, inserted(1));
        x.truncated(T, 1);
        x.wrote(T, 1, inserted(5));
        assert_eq!(x.get(T).1, inserted(6));
        x.roll_back(0);
        assert_eq!(x.get(T).1, inserted(1), "rows inserted after a rolled back TRUNCATE do not count");
        x.wrote(T, 1, inserted(7));
        x.truncated(T, 1);
        x.wrote(T, 1, inserted(2));
        x.release(0);
        assert_eq!(x.get(T).1, inserted(2), "a released TRUNCATE is the outer level's");
    }

    #[test]
    fn a_rolled_back_transaction_counts_but_a_statement_run_again_does_not_count_twice() {
        let db = TableStats::default();
        let mut x = XactStats::default();
        x.wrote(T, 0, inserted(1));
        x.record(Some(HashMap::new()));
        for _ in 0..2 {
            x.undo();
            x.scanned(T, ScanCounts { scans: 1, read: 3, fetched: 0 });
            x.wrote(T, 0, inserted(1));
        }
        x.wrote(T + 1, 0, inserted(1));
        x.now = 5;
        db.add(&mut x, false, |r| r == T);
        let s = db.get(T);
        assert_eq!((s.scans.scans, s.scans.read, s.rows, s.last_scan), (1, 3, inserted(2), Some(5)));
        assert_eq!(db.get(T + 1), RelationStats::default());
        assert_eq!((s.changed_since_analyze, s.inserted_since_vacuum), (0, 2));
        let mut x = XactStats::default();
        x.wrote(T, 0, inserted(4));
        x.wrote(T, 1, inserted(2));
        x.roll_back(0);
        db.add(&mut x, true, |_| true);
        assert_eq!((db.get(T).rows, db.get(T).changed_since_analyze), (inserted(8), 4));
        db.analyzed(T, 6);
        assert_eq!((db.get(T).changed_since_analyze, db.get(T).inserted_since_vacuum), (0, 8));
    }
}
