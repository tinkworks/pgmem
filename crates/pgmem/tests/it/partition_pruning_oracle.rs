//! Partition pruning must never leave out a partition with a matching row (#414). Generated
//! WHERE clauses (fixed seed, bounded size) over partitioned tables of every shape pruning
//! handles: in one transaction a SELECT (which reads every partition: pgmem prunes only the
//! locks of a query), a DELETE ... RETURNING and an UPDATE ... RETURNING (which run only on
//! the partitions pruning keeps) must return the same rows, or fail with the same SQLSTATE,
//! and every partition holding a returned row must be locked. Each clause runs with its
//! values as constants and, for integer keys, also as bound parameters. An UPDATE that sets
//! the key must change the same rows and lock the partitions it moves them to.
//!
//! Joins (inner, left, right, nested, full, with ON, USING and WHERE conditions) are checked
//! by deletion: a partition whose rows change a query's result must be locked by it, and
//! `DELETE ... USING` must delete the rows the matching SELECT finds.

use crate::support::{TestDb, sqlstate};
use postgres::Client;
use postgres::types::ToSql;

/// Clauses generated per table and mode.
const CLAUSES: usize = 120;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("small")
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Int,
    Text,
    Date,
}

struct Table {
    name: &'static str,
    setup: &'static str,
    /// Key columns and their type.
    keys: &'static [(&'static str, Kind)],
    /// Whether overflowing constants may be generated (single-column list and range levels
    /// fold them while pruning, as PostgreSQL does; elsewhere only the rows' evaluation fails).
    overflow: bool,
    /// Whether every key value has a partition, so an UPDATE may set the key to any value.
    movable: bool,
    /// Key values near the partition bounds, where a wrong comparison shows.
    points: &'static [i32],
}

const TABLES: &[Table] = &[
    Table {
        name: "ir",
        setup: "CREATE TABLE ir (k int, v int) PARTITION BY RANGE (k); \
                CREATE TABLE ir1 PARTITION OF ir FOR VALUES FROM (MINVALUE) TO (0); \
                CREATE TABLE ir2 PARTITION OF ir FOR VALUES FROM (0) TO (10); \
                CREATE TABLE ir3 PARTITION OF ir FOR VALUES FROM (20) TO (30); \
                CREATE TABLE ir4 PARTITION OF ir FOR VALUES FROM (30) TO (MAXVALUE); \
                CREATE TABLE ird PARTITION OF ir DEFAULT; \
                INSERT INTO ir SELECT k, k FROM generate_series(-12, 45, 3) k; INSERT INTO ir VALUES (NULL, 100)",
        keys: &[("k", Kind::Int)],
        overflow: true,
        movable: true,
        points: &[-1, 0, 9, 10, 19, 20, 29, 30],
    },
    Table {
        name: "ig",
        setup: "CREATE TABLE ig (k int, v int) PARTITION BY RANGE (k); \
                CREATE TABLE ig1 PARTITION OF ig FOR VALUES FROM (0) TO (10); \
                CREATE TABLE ig2 PARTITION OF ig FOR VALUES FROM (20) TO (30); \
                INSERT INTO ig SELECT k, k FROM generate_series(0, 9, 2) k; INSERT INTO ig SELECT k, k FROM generate_series(20, 29, 3) k",
        keys: &[("k", Kind::Int)],
        overflow: true,
        movable: false,
        points: &[-1, 0, 9, 10, 19, 20, 29, 30],
    },
    Table {
        name: "il",
        setup: "CREATE TABLE il (k int, v int) PARTITION BY LIST (k); \
                CREATE TABLE il1 PARTITION OF il FOR VALUES IN (1, 2); CREATE TABLE il2 PARTITION OF il FOR VALUES IN (3); \
                CREATE TABLE iln PARTITION OF il FOR VALUES IN (NULL); CREATE TABLE ild PARTITION OF il DEFAULT; \
                INSERT INTO il SELECT k, k FROM generate_series(-2, 8) k; INSERT INTO il VALUES (NULL, 100)",
        keys: &[("k", Kind::Int)],
        overflow: true,
        movable: true,
        points: &[0, 1, 2, 3, 4],
    },
    Table {
        name: "tl",
        setup: "CREATE TABLE tl (k text, v int) PARTITION BY LIST (k); \
                CREATE TABLE tl1 PARTITION OF tl FOR VALUES IN ('a', 'b'); CREATE TABLE tl2 PARTITION OF tl FOR VALUES IN ('c'); \
                CREATE TABLE tld PARTITION OF tl DEFAULT; \
                INSERT INTO tl VALUES ('a', 1), ('b', 2), ('c', 3), ('d', 4), ('e', 5), (NULL, 6)",
        keys: &[("k", Kind::Text)],
        overflow: false,
        movable: false,
        points: &[],
    },
    Table {
        name: "dr",
        setup: "CREATE TABLE dr (k date, v int) PARTITION BY RANGE (k); \
                CREATE TABLE dr1 PARTITION OF dr FOR VALUES FROM (MINVALUE) TO ('2024-01-01'); \
                CREATE TABLE dr2 PARTITION OF dr FOR VALUES FROM ('2024-01-01') TO ('2024-06-01'); \
                CREATE TABLE drd PARTITION OF dr DEFAULT; \
                INSERT INTO dr SELECT DATE '2023-09-01' + 30 * i, i FROM generate_series(0, 16) i; INSERT INTO dr VALUES (NULL, 100)",
        keys: &[("k", Kind::Date)],
        overflow: false,
        movable: false,
        points: &[],
    },
    Table {
        name: "nl",
        setup: "CREATE TABLE nl (a int, k int, v int) PARTITION BY LIST (a); \
                CREATE TABLE nl1 PARTITION OF nl FOR VALUES IN (1) PARTITION BY RANGE (k); \
                CREATE TABLE nl11 PARTITION OF nl1 FOR VALUES FROM (MINVALUE) TO (10); \
                CREATE TABLE nl12 PARTITION OF nl1 FOR VALUES FROM (10) TO (MAXVALUE); \
                CREATE TABLE nl2 PARTITION OF nl FOR VALUES IN (2) PARTITION BY LIST (k); \
                CREATE TABLE nl21 PARTITION OF nl2 FOR VALUES IN (1, 2, 3); CREATE TABLE nl2d PARTITION OF nl2 DEFAULT; \
                CREATE TABLE nld PARTITION OF nl DEFAULT; \
                INSERT INTO nl SELECT a, k, a * 100 + k FROM generate_series(0, 3) a, generate_series(-4, 16, 4) k",
        keys: &[("a", Kind::Int), ("k", Kind::Int)],
        overflow: true,
        movable: true,
        points: &[0, 1, 2, 3, 4, 9, 10, 11],
    },
    Table {
        name: "mr",
        setup: "CREATE TABLE mr (a int, k int, v int) PARTITION BY RANGE (a, k); \
                CREATE TABLE mr1 PARTITION OF mr FOR VALUES FROM (MINVALUE, MINVALUE) TO (5, 0); \
                CREATE TABLE mr2 PARTITION OF mr FOR VALUES FROM (5, 0) TO (MAXVALUE, MAXVALUE); \
                INSERT INTO mr SELECT a, k, a * 100 + k FROM generate_series(0, 9, 3) a, generate_series(-4, 4, 4) k",
        keys: &[("a", Kind::Int), ("k", Kind::Int)],
        overflow: false,
        movable: false,
        points: &[-1, 0, 4, 5, 6],
    },
    Table {
        name: "hh",
        setup: "CREATE TABLE hh (k int, v int) PARTITION BY HASH (k); \
                CREATE TABLE hh0 PARTITION OF hh FOR VALUES WITH (MODULUS 3, REMAINDER 0); \
                CREATE TABLE hh1 PARTITION OF hh FOR VALUES WITH (MODULUS 3, REMAINDER 1); \
                CREATE TABLE hh2 PARTITION OF hh FOR VALUES WITH (MODULUS 3, REMAINDER 2); \
                INSERT INTO hh SELECT k, k FROM generate_series(0, 11) k",
        keys: &[("k", Kind::Int)],
        overflow: false,
        movable: false,
        points: &[0, 1, 2, 3],
    },
    Table {
        name: "hm",
        setup: "CREATE TABLE hm (a int, k int, v int) PARTITION BY HASH (a, k); \
                CREATE TABLE hm0 PARTITION OF hm FOR VALUES WITH (MODULUS 4, REMAINDER 0); \
                CREATE TABLE hm1 PARTITION OF hm FOR VALUES WITH (MODULUS 4, REMAINDER 2); \
                CREATE TABLE hm2 PARTITION OF hm FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
                INSERT INTO hm SELECT a, k, a * 100 + k FROM generate_series(0, 4) a, generate_series(0, 4) k; \
                INSERT INTO hm VALUES (NULL, 1, 1000), (1, NULL, 1001), (NULL, NULL, 1002)",
        keys: &[("a", Kind::Int), ("k", Kind::Int)],
        overflow: false,
        movable: true,
        points: &[0, 1, 2, 3, 4],
    },
    Table {
        name: "md",
        setup: "CREATE TABLE md (a int, k int, v int) PARTITION BY RANGE (a, k); \
                CREATE TABLE md1 PARTITION OF md FOR VALUES FROM (MINVALUE, MINVALUE) TO (2, 0); \
                CREATE TABLE md2 PARTITION OF md FOR VALUES FROM (2, 0) TO (2, MAXVALUE); \
                CREATE TABLE md3 PARTITION OF md FOR VALUES FROM (4, MINVALUE) TO (6, 5); \
                CREATE TABLE mdd PARTITION OF md DEFAULT; \
                INSERT INTO md SELECT a, k, a * 100 + k FROM generate_series(0, 8) a, generate_series(-4, 8, 2) k; \
                INSERT INTO md VALUES (NULL, 1, 1000), (1, NULL, 1001)",
        keys: &[("a", Kind::Int), ("k", Kind::Int)],
        overflow: false,
        movable: true,
        points: &[-1, 0, 1, 2, 3, 4, 5, 6],
    },
];

/// One generated clause: its text and, with parameters, their values.
struct Gen<'r> {
    rng: &'r mut Rng,
    /// The columns compared: their text (bare or qualified) and type.
    cols: Vec<(String, Kind)>,
    /// The non-key column, for conditions that prune nothing.
    other: String,
    overflow: bool,
    points: &'static [i32],
    params: Option<Vec<Option<i32>>>,
}

impl<'r> Gen<'r> {
    fn for_table(rng: &'r mut Rng, table: &'static Table, params: Option<Vec<Option<i32>>>) -> Self {
        let mut cols = Vec::new();
        for (k, kind) in table.keys {
            cols.extend([(k.to_string(), *kind), (k.to_string(), *kind), (format!("{}.{k}", table.name), *kind)]);
        }
        Gen { rng, cols, other: "v".to_owned(), overflow: table.overflow, points: table.points, params }
    }

    fn int(&mut self) -> Option<i32> {
        if self.rng.chance(8) {
            None
        } else if !self.points.is_empty() && self.rng.chance(50) {
            Some(self.points[self.rng.below(self.points.len())])
        } else {
            Some(i32::try_from(self.rng.below(70)).expect("small") - 15)
        }
    }

    /// A value of `kind`, as a literal, or with parameters (integers) as `$n`.
    fn value(&mut self, kind: Kind, may_bind: bool) -> String {
        match kind {
            Kind::Int => {
                let v = self.int();
                match &mut self.params {
                    Some(params) if may_bind => {
                        params.push(v);
                        format!("${}", params.len())
                    }
                    _ => v.map_or_else(|| "NULL".to_owned(), |v| v.to_string()),
                }
            }
            Kind::Text if self.rng.chance(8) => "NULL".to_owned(),
            Kind::Text => format!("'{}'", ["a", "b", "c", "d", "e", "f", ""][self.rng.below(7)]),
            Kind::Date if self.rng.chance(8) => "NULL".to_owned(),
            Kind::Date => {
                format!("'2024-{:02}-{:02}'", 1 + self.rng.below(12), 1 + self.rng.below(28))
                    + if self.rng.chance(50) { "" } else { "::date" }
            }
        }
    }

    fn type_name(kind: Kind) -> &'static str {
        match kind {
            Kind::Int => "int",
            Kind::Text => "text",
            Kind::Date => "date",
        }
    }

    fn atom(&mut self) -> String {
        let (col, kind) = self.cols[self.rng.below(self.cols.len())].clone();
        let op = ["=", "<>", "<", "<=", ">", ">=", "!="][self.rng.below(7)];
        match self.rng.below(10) {
            0 | 1 => {
                let v = self.value(kind, true);
                if self.rng.chance(30) { format!("{v} {op} {col}") } else { format!("{col} {op} {v}") }
            }
            2 => {
                let n = 1 + self.rng.below(3);
                let items: Vec<String> = (0..n).map(|_| self.value(kind, true)).collect();
                format!("{col} {}IN ({})", if self.rng.chance(40) { "NOT " } else { "" }, items.join(", "))
            }
            3 => {
                let n = self.rng.below(4);
                let items: Vec<String> = (0..n).map(|_| self.value(kind, false)).collect();
                let quant = if self.rng.chance(30) { "ALL" } else { "ANY" };
                format!("{col} {op} {quant} (ARRAY[{}]::{}[])", items.join(", "), Self::type_name(kind))
            }
            4 => {
                let (lo, hi) = (self.value(kind, true), self.value(kind, true));
                let not = if self.rng.chance(30) { "NOT " } else { "" };
                let sym = if self.rng.chance(30) { "SYMMETRIC " } else { "" };
                format!("{col} {not}BETWEEN {sym}{lo} AND {hi}")
            }
            5 => format!("{col} IS {}NULL", if self.rng.chance(50) { "NOT " } else { "" }),
            6 => {
                let v = self.value(Kind::Int, true);
                format!("{} > {v}", self.other)
            }
            7 if kind == Kind::Int => {
                let (a, b) = (self.rng.below(12), self.rng.below(5));
                let big = if self.overflow && self.rng.chance(10) { "2147483647 + " } else { "" };
                match self.rng.below(3) {
                    0 => format!("{col} {op} {big}{a} - {b}"),
                    1 => format!("{col} {op} -{a} * {b}"),
                    _ => format!("{col} = {a}::bigint"),
                }
            }
            _ => {
                let v = self.value(kind, true);
                format!("{col} {op} {v}")
            }
        }
    }

    fn clause(&mut self, depth: usize) -> String {
        if depth == 0 || self.rng.chance(35) {
            return if self.rng.chance(20) { format!("NOT ({})", self.atom()) } else { self.atom() };
        }
        match self.rng.below(5) {
            0 | 1 => format!("({} AND {})", self.clause(depth - 1), self.clause(depth - 1)),
            2 | 3 => format!("({} OR {})", self.clause(depth - 1), self.clause(depth - 1)),
            _ => format!("NOT ({})", self.clause(depth - 1)),
        }
    }

    /// A new key value for `UPDATE ... SET col = ...`.
    fn new_key(&mut self, col: &str) -> String {
        match self.rng.below(4) {
            0 => format!("{col} + {}", self.rng.below(12)),
            1 => format!("-{col}"),
            _ => self.value(Kind::Int, true),
        }
    }
}

/// How many parameters `clause` uses: the highest `$n` in it.
fn clause_params(clause: &str) -> usize {
    clause.split('$').skip(1).filter_map(|s| s.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()).max().unwrap_or(0)
}

type Outcome = Result<Vec<Vec<Option<String>>>, String>;

fn rows(c: &mut Client, sql: &str, params: &[Option<i32>]) -> Outcome {
    let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
    let mut out: Vec<Vec<Option<String>>> = c
        .query(sql, &refs)
        .map_err(|e| sqlstate(&e))?
        .iter()
        .map(|r| (0..r.len()).map(|i| r.get::<_, Option<String>>(i)).collect())
        .collect();
    out.sort();
    Ok(out)
}

/// The partitions the session holds a lock on, by name.
fn locked(c: &mut Client) -> Vec<String> {
    c.query(
        "SELECT c.relname::text FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
         WHERE l.pid = pg_backend_pid() AND l.locktype = 'relation'",
        &[],
    )
    .expect("pg_locks")
    .iter()
    .map(|r| r.get(0))
    .collect()
}

/// `params` are the clause's, then those of `set_key`.
fn check(c: &mut Client, table: &Table, clause: &str, set_key: Option<&str>, all: &[Option<i32>]) -> Result<(), String> {
    let params = &all[..clause_params(clause)];
    let cols: Vec<String> = table.keys.iter().map(|(k, _)| format!("{k}::text")).collect();
    let list = format!("tableoid::regclass::text, v::text, {}", cols.join(", "));
    let name = table.name;
    c.batch_execute("BEGIN").expect("BEGIN");
    let read = rows(c, &format!("SELECT {list} FROM {name} WHERE {clause}"), params);
    let held = if read.is_ok() { locked(c) } else { Vec::new() };
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    if let Ok(read) = &read {
        for row in read {
            let part = row[0].clone().unwrap_or_default();
            if !held.contains(&part) {
                return Err(format!("partition {part} has a matching row but is not locked (locked: {held:?})"));
            }
        }
    }
    for dml in
        [format!("DELETE FROM {name} WHERE {clause} RETURNING {list}"), format!("UPDATE {name} SET v = v WHERE {clause} RETURNING {list}")]
    {
        c.batch_execute("BEGIN").expect("BEGIN");
        let written = rows(c, &dml, params);
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
        if written != read {
            return Err(format!("`{dml}` returned {written:?}, the SELECT {read:?}"));
        }
    }
    if let Some(set) = set_key {
        let dml = format!("UPDATE {name} SET {set} WHERE {clause} RETURNING tableoid::regclass::text, v::text");
        c.batch_execute("BEGIN").expect("BEGIN");
        let moved = rows(c, &dml, all);
        let held = if moved.is_ok() { locked(c) } else { Vec::new() };
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
        if moved.as_ref().is_err_and(|e| e == "23514") {
            // A row moved where no partition takes it.
            return Ok(());
        }
        let values = |r: &Outcome| {
            r.clone().map(|rows| {
                let mut v: Vec<Option<String>> = rows.into_iter().map(|r| r[1].clone()).collect();
                v.sort();
                v
            })
        };
        if values(&moved) != values(&read) {
            return Err(format!("`{dml}` returned {moved:?}, the SELECT {read:?}"));
        }
        for row in moved.unwrap_or_default() {
            let part = row[0].clone().unwrap_or_default();
            if !held.contains(&part) {
                return Err(format!("`{dml}` moved a row to {part} without locking it (locked: {held:?})"));
            }
        }
    }
    Ok(())
}

#[test]
fn pruned_statements_reach_every_matching_row() {
    let mut rng = Rng(0x5EED_0414_0000_0001);
    let mut failures = Vec::new();
    for table in TABLES {
        let db = TestDb::new();
        let mut c = db.connect();
        c.batch_execute(table.setup).expect("setup");
        let bindable = table.keys.iter().all(|(_, k)| *k == Kind::Int);
        for with_params in [false, true] {
            if with_params && !bindable {
                continue;
            }
            for _ in 0..CLAUSES {
                let mut g = Gen::for_table(&mut rng, table, with_params.then(Vec::new));
                let clause = g.clause(3);
                let key = table.keys[table.keys.len() - 1].0;
                let set_key = table.movable.then(|| format!("{key} = {}", g.new_key(key)));
                let params = g.params.take().unwrap_or_default();
                if let Err(e) = check(&mut c, table, &clause, set_key.as_deref(), &params) {
                    failures.push(format!("{}: WHERE {clause}, SET {set_key:?} with {params:?}: {e}", table.name));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

/// The tables joined: `a` by list with a NULL and a default partition, `b` by range with
/// MINVALUE, a gap and a default, `w` not partitioned.
const JOINED: &str = "CREATE TABLE a (k int, v int) PARTITION BY LIST (k); \
    CREATE TABLE a1 PARTITION OF a FOR VALUES IN (1, 2); CREATE TABLE a2 PARTITION OF a FOR VALUES IN (3); \
    CREATE TABLE an PARTITION OF a FOR VALUES IN (NULL); CREATE TABLE ad PARTITION OF a DEFAULT; \
    INSERT INTO a SELECT k, k FROM generate_series(-2, 8) k; INSERT INTO a VALUES (NULL, 100); \
    CREATE TABLE b (k int, v int) PARTITION BY RANGE (k); \
    CREATE TABLE b1 PARTITION OF b FOR VALUES FROM (MINVALUE) TO (0); \
    CREATE TABLE b2 PARTITION OF b FOR VALUES FROM (0) TO (3); \
    CREATE TABLE b3 PARTITION OF b FOR VALUES FROM (6) TO (MAXVALUE); \
    CREATE TABLE bd PARTITION OF b DEFAULT; \
    INSERT INTO b SELECT k, 200 + k FROM generate_series(-3, 9) k; INSERT INTO b VALUES (NULL, 300); \
    CREATE TABLE w (k int, v int); INSERT INTO w SELECT k, 400 + k FROM generate_series(0, 5) k; INSERT INTO w VALUES (NULL, 500)";

const JOINED_PARTITIONS: &[&str] = &["a1", "a2", "an", "ad", "b1", "b2", "b3", "bd"];

/// One generated join: the SELECT, and with parameters their values.
fn join_query(g: &mut Gen<'_>) -> String {
    let both = |g: &mut Gen<'_>, depth| {
        g.cols = vec![("a.k".to_owned(), Kind::Int), ("b.k".to_owned(), Kind::Int)];
        g.other = "a.v".to_owned();
        g.clause(depth)
    };
    let one = |g: &mut Gen<'_>, t: &str| {
        g.cols = vec![(format!("{t}.k"), Kind::Int)];
        g.other = format!("{t}.v");
        g.clause(2)
    };
    let (from, using) = match g.rng.below(12) {
        8 => ("a JOIN b USING (k)".to_owned(), true),
        9 => ("a LEFT JOIN b USING (k)".to_owned(), true),
        10 => ("a JOIN w ON w.k = a.k JOIN b ON b.k = w.k".to_owned(), false),
        11 => ("b RIGHT JOIN a USING (k)".to_owned(), true),
        0 => ("a JOIN b ON a.k = b.k".to_owned(), false),
        1 => ("a, b".to_owned(), false),
        2 => (format!("a LEFT JOIN b ON a.k = b.k AND {}", if g.rng.chance(50) { one(g, "b") } else { both(g, 1) }), false),
        3 => (format!("a LEFT JOIN b ON a.k = b.k JOIN w ON {}", both(g, 1)), false),
        4 => (format!("w LEFT JOIN (a LEFT JOIN b ON b.k = a.k) ON w.k = a.k AND {}", both(g, 1)), false),
        5 => (format!("a RIGHT JOIN b ON a.k = b.k AND {}", one(g, "a")), false),
        6 => ("a FULL JOIN b ON a.k = b.k".to_owned(), false),
        _ => ("a FULL JOIN b USING (k)".to_owned(), true),
    };
    let mut sql = format!("SELECT a.v::text, b.v::text FROM {from}");
    if g.rng.chance(80) {
        let mut clause = both(g, 2);
        if using && g.rng.chance(50) {
            g.cols = vec![("k".to_owned(), Kind::Int)];
            clause = format!("({clause} AND {})", g.clause(1));
        }
        if g.rng.chance(40) {
            // A top-level `col = value`, for equivalence classes.
            let col = ["a.k", "b.k"][g.rng.below(2)];
            let v = g.value(Kind::Int, true);
            clause = format!("{col} = {v} AND {clause}");
        }
        sql = format!("{sql} WHERE {clause}");
    }
    sql
}

/// The partitions of `JOINED` whose rows change the result of `sql`: each is emptied in turn.
fn mattering(c: &mut Client, sql: &str, params: &[Option<i32>], whole: &Outcome) -> Vec<&'static str> {
    let mut out = Vec::new();
    for part in JOINED_PARTITIONS {
        c.batch_execute(&format!("BEGIN; DELETE FROM {part}")).expect("empty a partition");
        let without = rows(c, sql, params);
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
        if without != *whole {
            out.push(*part);
        }
    }
    out
}

fn check_join(c: &mut Client, sql: &str, params: &[Option<i32>]) -> Result<(), String> {
    c.batch_execute("BEGIN").expect("BEGIN");
    let read = rows(c, sql, params);
    let held = if read.is_ok() { locked(c) } else { Vec::new() };
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    if read.is_err() {
        return Ok(());
    }
    for part in mattering(c, sql, params, &read) {
        if !held.iter().any(|h| h == part) {
            return Err(format!("emptying {part} changes the result but it is not locked (locked: {held:?})"));
        }
    }
    Ok(())
}

/// `DELETE FROM a USING b` and `UPDATE a ... FROM b` reach the rows the SELECT of the same
/// join finds.
fn check_delete_using(c: &mut Client, clause: &str, params: &[Option<i32>]) -> Result<(), String> {
    let found = rows(c, &format!("SELECT DISTINCT a.v::text FROM a, b WHERE a.k = b.k AND {clause}"), params);
    for dml in [
        format!("DELETE FROM a USING b WHERE a.k = b.k AND {clause} RETURNING a.v::text"),
        format!("UPDATE a SET v = a.v FROM b WHERE a.k = b.k AND {clause} RETURNING a.v::text"),
    ] {
        c.batch_execute("BEGIN").expect("BEGIN");
        let written = rows(c, &dml, params).map(|mut r| {
            r.dedup();
            r
        });
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
        if written != found {
            return Err(format!("`{dml}` returned {written:?}, the SELECT {found:?}"));
        }
    }
    Ok(())
}

#[test]
fn pruned_joins_lock_every_partition_that_matters() {
    let mut rng = Rng(0x5EED_0414_0000_0002);
    let db = TestDb::new();
    let mut c = db.connect();
    c.batch_execute(JOINED).expect("setup");
    let mut failures = Vec::new();
    for with_params in [false, true] {
        for _ in 0..CLAUSES {
            let mut g = Gen {
                rng: &mut rng,
                cols: Vec::new(),
                other: String::new(),
                overflow: false,
                points: &[-1, 0, 1, 2, 3, 5, 6],
                params: with_params.then(Vec::new),
            };
            let sql = join_query(&mut g);
            let params = g.params.take().unwrap_or_default();
            if let Err(e) = check_join(&mut c, &sql, &params) {
                failures.push(format!("{sql} with {params:?}: {e}"));
            }
            let mut g = Gen { params: with_params.then(Vec::new), ..g };
            g.cols = vec![("a.k".to_owned(), Kind::Int), ("b.k".to_owned(), Kind::Int)];
            g.other = "a.v".to_owned();
            let clause = g.clause(2);
            let params = g.params.take().unwrap_or_default();
            if let Err(e) = check_delete_using(&mut c, &clause, &params) {
                failures.push(format!("USING: {clause} with {params:?}: {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}
