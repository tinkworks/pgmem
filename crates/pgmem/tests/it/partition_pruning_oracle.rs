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
use postgres::types::{ToSql, Type as PgType};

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
    Timestamp,
    Timestamptz,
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

/// Timestamp keys, in a time zone where a day is not UTC's.
const TIME_TABLES: &[Table] = &[
    Table {
        name: "sr",
        setup: "SET TIME ZONE 'America/New_York'; CREATE TABLE sr (k timestamp, v int) PARTITION BY RANGE (k); \
                CREATE TABLE sr1 PARTITION OF sr FOR VALUES FROM (MINVALUE) TO ('2024-02-01'); \
                CREATE TABLE sr2 PARTITION OF sr FOR VALUES FROM ('2024-02-01') TO ('2024-04-01'); \
                CREATE TABLE sr3 PARTITION OF sr FOR VALUES FROM ('2024-05-01') TO ('2024-06-01'); \
                CREATE TABLE srd PARTITION OF sr DEFAULT; \
                INSERT INTO sr SELECT d + t, extract(month FROM d) * 100 + extract(hour FROM t) \
                FROM generate_series(timestamp '2024-01-01', '2024-08-01', '1 month') d, (VALUES (interval '0'), ('-1 us'), ('4 hours'), ('5 hours')) t(t); \
                INSERT INTO sr VALUES (NULL, 100)",
        keys: &[("k", Kind::Timestamp)],
        overflow: false,
        movable: false,
        points: &[],
    },
    Table {
        name: "zr",
        setup: "SET TIME ZONE 'America/New_York'; CREATE TABLE zr (k timestamptz, v int) PARTITION BY RANGE (k); \
                CREATE TABLE zr1 PARTITION OF zr FOR VALUES FROM (MINVALUE) TO ('2024-02-01'); \
                CREATE TABLE zr2 PARTITION OF zr FOR VALUES FROM ('2024-02-01') TO ('2024-04-01'); \
                CREATE TABLE zr3 PARTITION OF zr FOR VALUES FROM ('2024-05-01') TO ('2024-06-01'); \
                CREATE TABLE zrd PARTITION OF zr DEFAULT; \
                INSERT INTO zr SELECT d + t, extract(month FROM d) * 100 + extract(hour FROM t) \
                FROM generate_series(timestamptz '2024-01-01', '2024-08-01', '1 month') d, (VALUES (interval '0'), ('-1 us'), ('4 hours'), ('5 hours')) t(t); \
                INSERT INTO zr VALUES (NULL, 100)",
        keys: &[("k", Kind::Timestamptz)],
        overflow: false,
        movable: false,
        points: &[],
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
            Kind::Date | Kind::Timestamp | Kind::Timestamptz if self.rng.chance(8) => "NULL".to_owned(),
            Kind::Date => {
                format!("'2024-{:02}-{:02}'", 1 + self.rng.below(12), 1 + self.rng.below(28))
                    + if self.rng.chance(50) { "" } else { "::date" }
            }
            Kind::Timestamp | Kind::Timestamptz => {
                let day = format!("2024-{:02}-{:02}", 1 + self.rng.below(8), [1, 15][self.rng.below(2)]);
                let time = ["", " 04:00", " 05:00", " 23:59:59.999999", " 00:00-05"][self.rng.below(5)];
                let ty = Self::type_name(kind);
                match self.rng.below(5) {
                    0 | 1 => format!("'{day}{time}'"),
                    2 => format!("{ty} '{day}{time}'"),
                    3 => format!("'{day}{time}'::{ty}"),
                    // Of another type, or cast when the statement runs.
                    _ => format!("'{day}'::{}", ["date", "timestamp", "timestamptz", "text::timestamptz"][self.rng.below(4)]),
                }
            }
        }
    }

    fn type_name(kind: Kind) -> &'static str {
        match kind {
            Kind::Int => "int",
            Kind::Text => "text",
            Kind::Date => "date",
            Kind::Timestamp => "timestamp",
            Kind::Timestamptz => "timestamptz",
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
                let mut items: Vec<String> = (0..n).map(|_| self.value(kind, true)).collect();
                // A NULL gives the list its type, as which the literals are read, offset and all.
                if matches!(kind, Kind::Date | Kind::Timestamp | Kind::Timestamptz) && self.rng.chance(40) {
                    items.push(format!("'2024-{:02}-01 {}'", 1 + self.rng.below(8), ["02:00+05", "22:00-05"][self.rng.below(2)]));
                    items.push(format!("NULL::{}", ["date", "timestamp", "timestamptz"][self.rng.below(3)]));
                }
                format!("{col} {}IN ({})", if self.rng.chance(40) { "NOT " } else { "" }, items.join(", "))
            }
            3 => {
                let n = self.rng.below(4);
                let items: Vec<String> = (0..n).map(|_| self.value(kind, false)).collect();
                let quant = if self.rng.chance(30) { "ALL" } else { "ANY" };
                // Without a cast the elements give the array its type, and its untyped literals theirs.
                if n > 0 && matches!(kind, Kind::Date | Kind::Timestamp | Kind::Timestamptz) && self.rng.chance(60) {
                    let of = ["date", "date", "timestamp", "timestamptz"][self.rng.below(4)];
                    // A NULL gives it too, and prunes nothing that would hide a misread literal.
                    let typed =
                        if self.rng.chance(40) { format!("NULL::{of}") } else { format!("{of} '2024-{:02}-01'", 1 + self.rng.below(8)) };
                    return format!("{col} {op} {quant} (ARRAY[{}, {typed}])", items.join(", "));
                }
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
    reach_every_matching_row(TABLES, Rng(0x5EED_0414_0000_0001));
}

#[test]
fn pruned_statements_on_timestamp_keys_reach_every_matching_row() {
    reach_every_matching_row(TIME_TABLES, Rng(0x5EED_0142_0000_0001));
}

fn reach_every_matching_row(tables: &'static [Table], mut rng: Rng) {
    let mut failures = Vec::new();
    for table in tables {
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

// Differential: the partitions each statement locks, against PostgreSQL 18's. On PostgreSQL
// (`PGMEM_TEST_DSN`, CI's postgres-fidelity job) the tests record what it locks and fail when
// the committed snapshot (`partition_locks_*.pg18.txt`) differs, printing the new one; with
// `PGMEM_UPDATE_SNAPSHOT=1` they write it. On pgmem they compare against the snapshot: the
// row count and SQLSTATE match, every partition pgmem leaves unlocked can be emptied without
// changing the result (the deletion oracle), and pgmem locks exactly the partitions
// PostgreSQL does (one more is an extra wait, one fewer a missing one).

/// A value bound in text format, as drivers that send text do: its type is what the server
/// inferred for the parameter.
#[derive(Debug)]
struct TextParam(Option<String>);

impl ToSql for TextParam {
    fn to_sql(
        &self,
        _: &postgres::types::Type,
        out: &mut postgres::types::private::BytesMut,
    ) -> Result<postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            None => Ok(postgres::types::IsNull::Yes),
            Some(s) => {
                out.extend_from_slice(s.as_bytes());
                Ok(postgres::types::IsNull::No)
            }
        }
    }

    fn accepts(_: &postgres::types::Type) -> bool {
        true
    }

    fn encode_format(&self, _: &postgres::types::Type) -> postgres::types::Format {
        postgres::types::Format::Text
    }

    postgres::types::to_sql_checked!();
}

/// A value's binary wire form, as received.
struct RawValue(Vec<u8>);

impl<'a> postgres::types::FromSql<'a> for RawValue {
    fn from_sql(_: &postgres::types::Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(RawValue(raw.to_vec()))
    }

    fn accepts(_: &postgres::types::Type) -> bool {
        true
    }
}

/// A fixture: its tables, and each leaf partition with the partitioned table it belongs to.
struct Fixture {
    name: &'static str,
    setup: &'static str,
    leaves: &'static [(&'static str, &'static str)],
    /// The committed snapshot of PostgreSQL 18's answers, and its path.
    snapshot: &'static str,
    path: &'static str,
}

/// One statement: its text and the values bound to `$1`, `$2`, ... (None: NULL).
#[derive(Clone)]
struct Stmt {
    sql: String,
    params: Vec<Option<String>>,
}

impl Stmt {
    /// The statement as the lists name it: its text, then ` | ` and the values (NULL: `\\N`).
    fn key(&self) -> String {
        if self.params.is_empty() {
            return self.sql.clone();
        }
        let params: Vec<&str> = self.params.iter().map(|p| p.as_deref().unwrap_or("\\N")).collect();
        format!("{} | {}", self.sql, params.join(";"))
    }
}

/// What a statement did: `rows n` or `ERR sqlstate`, and the leaf partitions it locked.
#[derive(Clone, PartialEq, Debug)]
struct Seen {
    outcome: String,
    locks: Vec<String>,
}

type RawRows = Result<Vec<Vec<Option<Vec<u8>>>>, String>;

fn run_raw(c: &mut Client, s: &Stmt) -> RawRows {
    let params: Vec<TextParam> = s.params.iter().cloned().map(TextParam).collect();
    let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
    let mut out: Vec<Vec<Option<Vec<u8>>>> = c
        .query(s.sql.as_str(), &refs)
        .map_err(|e| sqlstate(&e))?
        .iter()
        .map(|r| (0..r.len()).map(|i| r.get::<_, Option<RawValue>>(i).map(|v| v.0)).collect())
        .collect();
    out.sort();
    Ok(out)
}

/// Runs `s` with `enable_partition_pruning` off, in a transaction it rolls back.
fn unpruned(c: &mut Client, s: &Stmt) -> RawRows {
    c.batch_execute("BEGIN; SET LOCAL enable_partition_pruning = off").expect("BEGIN");
    let rows = run_raw(c, s);
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    rows
}

/// Runs `s` in a transaction it rolls back: its result and the leaves of `f` it locked.
fn observe(c: &mut Client, f: &Fixture, s: &Stmt) -> (RawRows, Seen) {
    c.batch_execute("BEGIN").expect("BEGIN");
    let rows = run_raw(c, s);
    let locks = if rows.is_ok() {
        let mut held: Vec<String> = locked(c).into_iter().filter(|l| f.leaves.iter().any(|(leaf, _)| leaf == l)).collect();
        held.sort();
        held.dedup();
        held
    } else {
        Vec::new()
    };
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    let outcome = match &rows {
        Ok(r) => format!("rows {}", r.len()),
        Err(code) => format!("ERR {code}"),
    };
    (rows, Seen { outcome, locks })
}

fn snapshot_line(s: &Stmt, seen: &Seen) -> String {
    format!("{}\t{}\t{}", s.key(), seen.outcome, if seen.locks.is_empty() { "-".to_owned() } else { seen.locks.join(",") })
}

/// The snapshot's entries by statement key.
fn parse_snapshot(text: &str) -> std::collections::BTreeMap<String, Seen> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let parts: Vec<&str> = line.split('\t').collect();
        assert_eq!(parts.len(), 3, "snapshot line `{line}`");
        let locks = if parts[2] == "-" { Vec::new() } else { parts[2].split(',').map(str::to_owned).collect() };
        out.insert(parts[0].to_owned(), Seen { outcome: parts[1].to_owned(), locks });
    }
    out
}

/// The pgmem side: rows, the deletion oracle, and the locks against PostgreSQL's `pg`.
/// Returns the failures.
fn compare(f: &Fixture, stmts: &[Stmt], pg: &std::collections::BTreeMap<String, Seen>) -> Vec<String> {
    compare_on(&TestDb::pgmem(), f, stmts, pg)
}

fn compare_on(db: &TestDb, f: &Fixture, stmts: &[Stmt], pg: &std::collections::BTreeMap<String, Seen>) -> Vec<String> {
    let mut c = db.connect();
    c.batch_execute(f.setup).expect("setup");
    let mut failures = Vec::new();
    for s in stmts {
        let key = s.key();
        let (rows, seen) = observe(&mut c, f, s);
        // A missing lock never changes rows: the statement gives what it gives with no
        // partition pruned (an UPDATE or DELETE runs only on the partitions it locks).
        let unpruned = unpruned(&mut c, s);
        if unpruned != rows {
            failures.push(format!("{key}: pruned {rows:?}, with enable_partition_pruning off {unpruned:?}"));
        }
        let Some(theirs) = pg.get(&key) else {
            failures.push(format!("{key}: not in the snapshot (run the test on postgres:18)"));
            continue;
        };
        if seen.outcome != theirs.outcome {
            failures.push(format!("{key}: pgmem {}, PostgreSQL {}", seen.outcome, theirs.outcome));
            continue;
        }
        let Ok(rows) = rows else { continue };
        // The deletion oracle: a leaf left unlocked holds no row the result depends on. One
        // PostgreSQL locks is a missing lock, reported below.
        let words: Vec<&str> = s.sql.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_').collect();
        for (leaf, table) in f.leaves {
            if seen.locks.iter().chain(&theirs.locks).any(|l| l == leaf) || !words.contains(table) {
                continue;
            }
            c.batch_execute(&format!("BEGIN; DELETE FROM {leaf}")).expect("empty a partition");
            let without = run_raw(&mut c, s);
            c.batch_execute("ROLLBACK").expect("ROLLBACK");
            if without.as_ref() != Ok(&rows) {
                failures.push(format!("{key}: emptying {leaf} changes the result but it is not locked (locked: {:?})", seen.locks));
            }
        }
        let extra: Vec<&String> = seen.locks.iter().filter(|l| !theirs.locks.contains(l)).collect();
        if !extra.is_empty() {
            failures
                .push(format!("{key}: locks {extra:?}, which PostgreSQL does not (pgmem {:?}, PostgreSQL {:?})", seen.locks, theirs.locks));
        }
        let missing: Vec<&String> = theirs.locks.iter().filter(|l| !seen.locks.contains(l)).collect();
        if !missing.is_empty() {
            failures.push(format!(
                "{key}: does not lock {missing:?}, which PostgreSQL does (pgmem {:?}, PostgreSQL {:?})",
                seen.locks, theirs.locks
            ));
        }
    }
    failures
}

/// Runs the differential check of fixture `f` over `stmts`.
fn differential(f: &Fixture, stmts: &[Stmt]) {
    let probe = TestDb::new();
    if !probe.is_real_postgres() {
        drop(probe);
        let pg = parse_snapshot(f.snapshot);
        if pg.is_empty() {
            // Not recorded yet: the postgres-fidelity job prints the snapshot to commit.
            eprintln!("{}: the snapshot is empty; only the postgres:18 run checks it", f.path);
            return;
        }
        let failures = compare(f, stmts, &pg);
        assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
        return;
    }
    // PostgreSQL: record, and compare with the committed snapshot.
    let mut c = probe.connect();
    c.batch_execute(f.setup).expect("setup");
    let mut fresh = std::collections::BTreeMap::new();
    let mut text = format!(
        "# PostgreSQL 18's answers for the {} statements of partition_pruning_oracle.rs, tab-separated: the\n\
         # statement (` | ` and its parameters), the outcome, the leaf partitions it locked. Recorded by CI's postgres-fidelity job (postgres:18); regenerate with\n\
         # PGMEM_TEST_DSN=... PGMEM_UPDATE_SNAPSHOT=1 cargo nextest run -p pgmem --test it partition_locks_match\n",
        f.name
    );
    for s in stmts {
        let (_, seen) = observe(&mut c, f, s);
        text.push_str(&snapshot_line(s, &seen));
        text.push('\n');
        fresh.insert(s.key(), seen);
    }
    drop(c);
    drop(probe);
    if std::env::var("PGMEM_UPDATE_SNAPSHOT").is_ok_and(|v| v == "1") {
        std::fs::write(f.path, &text).expect("write the snapshot");
        return;
    }
    // What pgmem would report against this server's answers, for the log.
    let pgmem = TestDb::pgmem();
    let notes = compare_on(&pgmem, f, stmts, &fresh);
    if !notes.is_empty() {
        eprintln!("pgmem against these answers ({}):\n{}", notes.len(), notes.join("\n"));
    }
    if parse_snapshot(f.snapshot) != fresh {
        panic!("{} is stale; the snapshot PostgreSQL gives:\n----- BEGIN {} -----\n{text}----- END {} -----", f.path, f.name, f.name);
    }
}

/// The reviews' tables: list tables over int (`t`, `q`, `r`), bigint (`b`), smallint (`g`),
/// text (`s`) and varchar (`v`, `w`) with partitions `1` and `2` (`'a'` and `'b'`) and a
/// default; plain tables over a domain over int (`d`) and over text (`x`), numeric (`n`) and
/// `p` with an array; `h` hashed, `m` by range of two columns, `rg` by range with MINVALUE;
/// list tables over numeric (`kn`), date (`kt`), timestamp (`ks`) and a domain over int (`km`),
/// `ht` hashed over timestamp, `rs` by range over timestamp, `rm` by range of that and an int,
/// `kz` by range over timestamptz, and `sp` by list with a sub-partition by range; uuid keys by
/// list (`ku`) and hash (`hu`); expression keys by list (`xl`), range (`xr`), hash (`xh`), beside a
/// column (`xm`) and on two levels (`xs`); keys that cast a domain
/// over int to int (`de`, `dr`, `dk`)
/// or varchar to text (`vk`), a domain over text to text (`xk`, `xe`), or a column to its own type
/// (`tk`, `ck`, `ik`, `tl`, `cl`, `ie`); keys with a type modifier (`na` to `no`, `va` to `vh`)
/// and a NULL test and `coalesce` of a domain (`di`, `dc`),
/// and text to varchar (`tv`); casts within expressions, which matter or not by the type the operator,
/// function or common type takes (`ya` to `yp`); and keys that are an AND (`za`, `zr`) or an OR (`zo`,
/// and `zm` beside a column).
const SHAPES: Fixture = Fixture {
    name: "shapes",
    setup: "CREATE DOMAIN dint AS int; CREATE DOMAIN dtxt AS text; \
        CREATE TABLE t (k int, v int) PARTITION BY LIST (k); CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1); \
        CREATE TABLE t2 PARTITION OF t FOR VALUES IN (2); CREATE TABLE td PARTITION OF t DEFAULT; \
        INSERT INTO t VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE q (k int, v int) PARTITION BY LIST (k); CREATE TABLE q1 PARTITION OF q FOR VALUES IN (1); \
        CREATE TABLE q2 PARTITION OF q FOR VALUES IN (2); CREATE TABLE qd PARTITION OF q DEFAULT; \
        INSERT INTO q VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE r (k int, v int) PARTITION BY LIST (k); CREATE TABLE r1 PARTITION OF r FOR VALUES IN (1); \
        CREATE TABLE r2 PARTITION OF r FOR VALUES IN (2); CREATE TABLE rd PARTITION OF r DEFAULT; \
        INSERT INTO r VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE b (k bigint, v int) PARTITION BY LIST (k); CREATE TABLE b1 PARTITION OF b FOR VALUES IN (1); \
        CREATE TABLE b2 PARTITION OF b FOR VALUES IN (2); CREATE TABLE bd PARTITION OF b DEFAULT; \
        INSERT INTO b VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE g (k smallint, v int) PARTITION BY LIST (k); CREATE TABLE g1 PARTITION OF g FOR VALUES IN (1); \
        CREATE TABLE g2 PARTITION OF g FOR VALUES IN (2); CREATE TABLE gd PARTITION OF g DEFAULT; \
        INSERT INTO g VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE s (k text, v int) PARTITION BY LIST (k); CREATE TABLE s1 PARTITION OF s FOR VALUES IN ('a'); \
        CREATE TABLE s2 PARTITION OF s FOR VALUES IN ('b'); CREATE TABLE sd PARTITION OF s DEFAULT; \
        INSERT INTO s VALUES ('a', 1), ('b', 2), ('z', 7), (NULL, 0); \
        CREATE TABLE v (k varchar, v int) PARTITION BY LIST (k); CREATE TABLE v1 PARTITION OF v FOR VALUES IN ('a'); \
        CREATE TABLE v2 PARTITION OF v FOR VALUES IN ('b'); CREATE TABLE vd PARTITION OF v DEFAULT; \
        INSERT INTO v VALUES ('a', 1), ('b', 2), ('z', 7), (NULL, 0); \
        CREATE TABLE w (k varchar, v int) PARTITION BY LIST (k); CREATE TABLE w1 PARTITION OF w FOR VALUES IN ('a'); \
        CREATE TABLE w2 PARTITION OF w FOR VALUES IN ('b'); CREATE TABLE wd PARTITION OF w DEFAULT; \
        INSERT INTO w VALUES ('a', 1), ('b', 2), ('z', 7), (NULL, 0); \
        CREATE TABLE d (k dint); INSERT INTO d VALUES (1), (2); \
        CREATE TABLE x (k dtxt); INSERT INTO x VALUES ('a'), ('b'); \
        CREATE TABLE n (k numeric); INSERT INTO n VALUES (1), (2); \
        CREATE TABLE p (k int, arr int[], tx text); INSERT INTO p VALUES (1, '{1}', 'a'), (2, '{2}', 'b'), (3, NULL, NULL); \
        CREATE TABLE h (k int, z int) PARTITION BY HASH (k); \
        CREATE TABLE h0 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 0); \
        CREATE TABLE h1 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 1); \
        CREATE TABLE h2 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 2); \
        INSERT INTO h SELECT k, k FROM generate_series(0, 5) k; INSERT INTO h VALUES (NULL, 9); \
        CREATE TABLE m (a int, k int, y int) PARTITION BY RANGE (a, k); \
        CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (MINVALUE, MINVALUE) TO (1, 2); \
        CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1, 2) TO (3, MINVALUE); \
        CREATE TABLE m3 PARTITION OF m FOR VALUES FROM (3, MINVALUE) TO (MAXVALUE, MAXVALUE); \
        INSERT INTO m SELECT a, k, a * 10 + k FROM generate_series(0, 4) a, generate_series(0, 3) k; \
        CREATE TABLE rg (k int, v int) PARTITION BY RANGE (k); \
        CREATE TABLE rg1 PARTITION OF rg FOR VALUES FROM (MINVALUE) TO (10); \
        CREATE TABLE rg2 PARTITION OF rg FOR VALUES FROM (10) TO (20); \
        CREATE TABLE rg3 PARTITION OF rg FOR VALUES FROM (20) TO (MAXVALUE); \
        INSERT INTO rg VALUES (5, 5), (15, 15), (25, 25); \
        CREATE TABLE kn (k numeric, v int) PARTITION BY LIST (k); CREATE TABLE kn1 PARTITION OF kn FOR VALUES IN (1); \
        CREATE TABLE kn2 PARTITION OF kn FOR VALUES IN (2); CREATE TABLE knd PARTITION OF kn DEFAULT; \
        INSERT INTO kn VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE kt (k date, v int) PARTITION BY LIST (k); CREATE TABLE kt1 PARTITION OF kt FOR VALUES IN ('2020-01-01'); \
        CREATE TABLE kt2 PARTITION OF kt FOR VALUES IN ('2021-01-01'); CREATE TABLE ktd PARTITION OF kt DEFAULT; \
        INSERT INTO kt VALUES ('2020-01-01', 1), ('2021-01-01', 2), ('2027-01-01', 7), (NULL, 0); \
        CREATE TABLE ks (k timestamp, v int) PARTITION BY LIST (k); CREATE TABLE ks1 PARTITION OF ks FOR VALUES IN ('2020-01-01'); \
        CREATE TABLE ks2 PARTITION OF ks FOR VALUES IN ('2021-01-01 12:00'); CREATE TABLE ksd PARTITION OF ks DEFAULT; \
        INSERT INTO ks VALUES ('2020-01-01', 1), ('2021-01-01 12:00', 2), ('2027-01-01', 7), (NULL, 0); \
        CREATE TABLE ht (k timestamp, v int) PARTITION BY HASH (k); \
        CREATE TABLE ht0 PARTITION OF ht FOR VALUES WITH (MODULUS 3, REMAINDER 0); \
        CREATE TABLE ht1 PARTITION OF ht FOR VALUES WITH (MODULUS 3, REMAINDER 1); \
        CREATE TABLE ht2 PARTITION OF ht FOR VALUES WITH (MODULUS 3, REMAINDER 2); \
        INSERT INTO ht VALUES ('2020-01-01', 1), ('2021-01-01', 2), ('2021-01-01 12:00', 3), (NULL, 0); \
        CREATE TABLE rs (k timestamp, v int) PARTITION BY RANGE (k); \
        CREATE TABLE rs1 PARTITION OF rs FOR VALUES FROM ('2024-01-01') TO ('2024-01-01 12:00'); \
        CREATE TABLE rs2 PARTITION OF rs FOR VALUES FROM ('2024-01-01 12:00') TO ('2024-02-01'); \
        CREATE TABLE rs3 PARTITION OF rs FOR VALUES FROM ('2024-02-01') TO ('2024-03-01'); \
        INSERT INTO rs VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2), ('2024-02-01', 3); \
        CREATE TABLE rm (k timestamp, v int) PARTITION BY RANGE (k, v); \
        CREATE TABLE rm1 PARTITION OF rm FOR VALUES FROM ('2024-01-01', 0) TO ('2024-01-01 12:00', 0); \
        CREATE TABLE rm2 PARTITION OF rm FOR VALUES FROM ('2024-01-01 12:00', 0) TO ('2024-02-01', 0); \
        CREATE TABLE rm3 PARTITION OF rm FOR VALUES FROM ('2024-02-01', 0) TO ('2024-03-01', 0); \
        INSERT INTO rm VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2), ('2024-02-01', 3); \
        CREATE TABLE kz (k timestamptz, v int) PARTITION BY RANGE (k); \
        CREATE TABLE kz1 PARTITION OF kz FOR VALUES FROM (MINVALUE) TO ('2021-01-01 00:00+00'); \
        CREATE TABLE kz2 PARTITION OF kz FOR VALUES FROM ('2021-01-01 00:00+00') TO ('2022-01-01 00:00+00'); \
        CREATE TABLE kzd PARTITION OF kz DEFAULT; \
        INSERT INTO kz VALUES ('2020-01-01 00:00+00', 1), ('2021-01-01 12:00+00', 2), ('2027-01-01 00:00+00', 7), (NULL, 0); \
        CREATE TABLE km (k dint, v int) PARTITION BY LIST (k); CREATE TABLE km1 PARTITION OF km FOR VALUES IN (1); \
        CREATE TABLE km2 PARTITION OF km FOR VALUES IN (2); CREATE TABLE kmd PARTITION OF km DEFAULT; \
        INSERT INTO km VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE sp (a int, k int) PARTITION BY LIST (a); \
        CREATE TABLE sp1 PARTITION OF sp FOR VALUES IN (1) PARTITION BY RANGE (k); \
        CREATE TABLE sp11 PARTITION OF sp1 FOR VALUES FROM (MINVALUE) TO (3); CREATE TABLE sp1d PARTITION OF sp1 DEFAULT; \
        CREATE TABLE sp2 PARTITION OF sp FOR VALUES IN (2); CREATE TABLE spd PARTITION OF sp DEFAULT; \
        INSERT INTO sp SELECT a, k FROM (VALUES (1), (2), (3), (NULL)) x(a), (VALUES (1), (5), (NULL)) y(k); \
        CREATE TABLE ku (k uuid, v int) PARTITION BY LIST (k); \
        CREATE TABLE ku1 PARTITION OF ku FOR VALUES IN ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'); \
        CREATE TABLE ku2 PARTITION OF ku FOR VALUES IN ('b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'); CREATE TABLE kud PARTITION OF ku DEFAULT; \
        INSERT INTO ku VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 1), ('b0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 2), \
        ('c0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 7), (NULL, 0); \
        CREATE TABLE hu (k uuid, v int) PARTITION BY HASH (k); \
        CREATE TABLE hu0 PARTITION OF hu FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
        CREATE TABLE hu1 PARTITION OF hu FOR VALUES WITH (MODULUS 2, REMAINDER 1); INSERT INTO hu SELECT * FROM ku; \
        CREATE TABLE xl (k text, v int) PARTITION BY LIST (lower(k)); CREATE TABLE xl1 PARTITION OF xl FOR VALUES IN ('a'); \
        CREATE TABLE xl2 PARTITION OF xl FOR VALUES IN ('b'); CREATE TABLE xld PARTITION OF xl DEFAULT; \
        INSERT INTO xl VALUES ('A', 1), ('a', 2), ('B', 3), ('z', 7), (NULL, 0); \
        CREATE TABLE xr (a int, b int, v int) PARTITION BY RANGE ((a + b)); \
        CREATE TABLE xr1 PARTITION OF xr FOR VALUES FROM (0) TO (10); CREATE TABLE xr2 PARTITION OF xr FOR VALUES FROM (10) TO (20); \
        CREATE TABLE xrd PARTITION OF xr DEFAULT; INSERT INTO xr VALUES (1, 4, 1), (6, 6, 2), (20, 20, 3), (NULL, 1, 0); \
        CREATE TABLE xh (k text, v int) PARTITION BY HASH (lower(k)); \
        CREATE TABLE xh0 PARTITION OF xh FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
        CREATE TABLE xh1 PARTITION OF xh FOR VALUES WITH (MODULUS 2, REMAINDER 1); INSERT INTO xh SELECT * FROM xl; \
        CREATE TABLE xm (a int, b int) PARTITION BY RANGE ((a % 4), b); \
        CREATE TABLE xm1 PARTITION OF xm FOR VALUES FROM (0, 0) TO (2, 0); CREATE TABLE xm2 PARTITION OF xm FOR VALUES FROM (2, 0) TO (4, 0); \
        INSERT INTO xm VALUES (1, 5), (5, 1), (6, 1), (3, 2); \
        CREATE TABLE xs (a int, b int) PARTITION BY LIST ((a % 4)); \
        CREATE TABLE xs1 PARTITION OF xs FOR VALUES IN (1) PARTITION BY RANGE ((a / 4)); \
        CREATE TABLE xs11 PARTITION OF xs1 FOR VALUES FROM (0) TO (2); CREATE TABLE xs1d PARTITION OF xs1 DEFAULT; \
        CREATE TABLE xs2 PARTITION OF xs DEFAULT; INSERT INTO xs VALUES (1, 1), (5, 2), (13, 3), (2, 4), (NULL, 5); \
        CREATE TABLE de (k dint, v int) PARTITION BY LIST (((k::int) % 4)); CREATE TABLE de1 PARTITION OF de FOR VALUES IN (1); \
        CREATE TABLE de2 PARTITION OF de FOR VALUES IN (2); CREATE TABLE ded PARTITION OF de DEFAULT; \
        INSERT INTO de VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE dr (k dint, v int) PARTITION BY RANGE ((abs(k::int))); CREATE TABLE dr1 PARTITION OF dr FOR VALUES FROM (0) TO (2); \
        CREATE TABLE dr2 PARTITION OF dr FOR VALUES FROM (2) TO (4); CREATE TABLE drd PARTITION OF dr DEFAULT; \
        INSERT INTO dr VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE dk (k dint, v int) PARTITION BY LIST ((k::int)); CREATE TABLE dk1 PARTITION OF dk FOR VALUES IN (1); \
        CREATE TABLE dk2 PARTITION OF dk FOR VALUES IN (2); CREATE TABLE dkd PARTITION OF dk DEFAULT; \
        INSERT INTO dk VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE vk (k varchar, v int) PARTITION BY LIST ((k::text)); CREATE TABLE vk1 PARTITION OF vk FOR VALUES IN ('a'); \
        CREATE TABLE vk2 PARTITION OF vk FOR VALUES IN ('b'); CREATE TABLE vkd PARTITION OF vk DEFAULT; INSERT INTO vk SELECT * FROM v; \
        CREATE TABLE tk (k text, v int) PARTITION BY LIST ((k::text)); CREATE TABLE tk1 PARTITION OF tk FOR VALUES IN ('a'); \
        CREATE TABLE tk2 PARTITION OF tk FOR VALUES IN ('b'); CREATE TABLE tkd PARTITION OF tk DEFAULT; INSERT INTO tk SELECT * FROM s; \
        CREATE TABLE ck (k varchar, v int) PARTITION BY LIST ((k::varchar)); CREATE TABLE ck1 PARTITION OF ck FOR VALUES IN ('a'); \
        CREATE TABLE ck2 PARTITION OF ck FOR VALUES IN ('b'); CREATE TABLE ckd PARTITION OF ck DEFAULT; INSERT INTO ck SELECT * FROM v; \
        CREATE TABLE ik (k int, v int) PARTITION BY LIST ((k::int)); CREATE TABLE ik1 PARTITION OF ik FOR VALUES IN (1); \
        CREATE TABLE ik2 PARTITION OF ik FOR VALUES IN (2); CREATE TABLE ikd PARTITION OF ik DEFAULT; INSERT INTO ik SELECT * FROM t; \
        CREATE TABLE tl (k text, v int) PARTITION BY LIST (lower(k::text)); CREATE TABLE tl1 PARTITION OF tl FOR VALUES IN ('a'); \
        CREATE TABLE tl2 PARTITION OF tl FOR VALUES IN ('b'); CREATE TABLE tld PARTITION OF tl DEFAULT; INSERT INTO tl SELECT * FROM s; \
        CREATE TABLE cl (k varchar, v int) PARTITION BY LIST (lower(k::varchar)); CREATE TABLE cl1 PARTITION OF cl FOR VALUES IN ('a'); \
        CREATE TABLE cl2 PARTITION OF cl FOR VALUES IN ('b'); CREATE TABLE cld PARTITION OF cl DEFAULT; INSERT INTO cl SELECT * FROM v; \
        CREATE TABLE ie (k int, v int) PARTITION BY LIST ((k::int % 4)); CREATE TABLE ie1 PARTITION OF ie FOR VALUES IN (1); \
        CREATE TABLE ie2 PARTITION OF ie FOR VALUES IN (2); CREATE TABLE ied PARTITION OF ie DEFAULT; INSERT INTO ie SELECT * FROM t; \
        CREATE TABLE xk (k dtxt, v int) PARTITION BY LIST ((k::text)); CREATE TABLE xk1 PARTITION OF xk FOR VALUES IN ('a'); \
        CREATE TABLE xk2 PARTITION OF xk FOR VALUES IN ('b'); CREATE TABLE xkd PARTITION OF xk DEFAULT; INSERT INTO xk SELECT * FROM s; \
        CREATE TABLE xe (k dtxt, v int) PARTITION BY LIST (lower(k::text)); CREATE TABLE xe1 PARTITION OF xe FOR VALUES IN ('a'); \
        CREATE TABLE xe2 PARTITION OF xe FOR VALUES IN ('b'); CREATE TABLE xed PARTITION OF xe DEFAULT; INSERT INTO xe SELECT * FROM s; \
        CREATE TABLE na (k numeric(10,2), v int) PARTITION BY LIST (k); CREATE TABLE na1 PARTITION OF na FOR VALUES IN (1); \
        CREATE TABLE na2 PARTITION OF na FOR VALUES IN (2); CREATE TABLE nad PARTITION OF na DEFAULT; INSERT INTO na SELECT * FROM t; \
        CREATE TABLE nb (k numeric, v int) PARTITION BY LIST (k); CREATE TABLE nb1 PARTITION OF nb FOR VALUES IN (1); \
        CREATE TABLE nb2 PARTITION OF nb FOR VALUES IN (2); CREATE TABLE nbd PARTITION OF nb DEFAULT; INSERT INTO nb SELECT * FROM t; \
        CREATE TABLE nc (k numeric(12,3), v int) PARTITION BY LIST (k); CREATE TABLE nc1 PARTITION OF nc FOR VALUES IN (1); \
        CREATE TABLE nc2 PARTITION OF nc FOR VALUES IN (2); CREATE TABLE ncd PARTITION OF nc DEFAULT; INSERT INTO nc SELECT * FROM t; \
        CREATE TABLE ne (k numeric(10,2), v int) PARTITION BY LIST (k); CREATE TABLE ne1 PARTITION OF ne FOR VALUES IN (1); \
        CREATE TABLE ne2 PARTITION OF ne FOR VALUES IN (2); CREATE TABLE ned PARTITION OF ne DEFAULT; INSERT INTO ne SELECT * FROM t; \
        CREATE TABLE nk (k numeric(10,2), v int) PARTITION BY LIST ((k::numeric)); CREATE TABLE nk1 PARTITION OF nk FOR VALUES IN (1); \
        CREATE TABLE nk2 PARTITION OF nk FOR VALUES IN (2); CREATE TABLE nkd PARTITION OF nk DEFAULT; INSERT INTO nk SELECT * FROM t; \
        CREATE TABLE ns (k numeric(10,2), v int) PARTITION BY LIST ((k::numeric(10,2))); CREATE TABLE ns1 PARTITION OF ns FOR VALUES IN (1); \
        CREATE TABLE ns2 PARTITION OF ns FOR VALUES IN (2); CREATE TABLE nsd PARTITION OF ns DEFAULT; INSERT INTO ns SELECT * FROM t; \
        CREATE TABLE nm (k numeric(10,2), v int) PARTITION BY LIST ((k::numeric % 4)); CREATE TABLE nm1 PARTITION OF nm FOR VALUES IN (1); \
        CREATE TABLE nm2 PARTITION OF nm FOR VALUES IN (2); CREATE TABLE nmd PARTITION OF nm DEFAULT; INSERT INTO nm SELECT * FROM t; \
        CREATE TABLE no (k numeric(10,2), v int) PARTITION BY LIST ((k % 4)); CREATE TABLE no1 PARTITION OF no FOR VALUES IN (1); \
        CREATE TABLE no2 PARTITION OF no FOR VALUES IN (2); CREATE TABLE nod PARTITION OF no DEFAULT; INSERT INTO no SELECT * FROM t; \
        CREATE TABLE va (k varchar(10), v int) PARTITION BY LIST (k); CREATE TABLE va1 PARTITION OF va FOR VALUES IN ('a'); \
        CREATE TABLE va2 PARTITION OF va FOR VALUES IN ('b'); CREATE TABLE vad PARTITION OF va DEFAULT; INSERT INTO va SELECT * FROM v; \
        CREATE TABLE vb (k varchar(10), v int) PARTITION BY LIST ((k::varchar)); CREATE TABLE vb1 PARTITION OF vb FOR VALUES IN ('a'); \
        CREATE TABLE vb2 PARTITION OF vb FOR VALUES IN ('b'); CREATE TABLE vbd PARTITION OF vb DEFAULT; INSERT INTO vb SELECT * FROM v; \
        CREATE TABLE vc (k varchar(10), v int) PARTITION BY LIST ((k::varchar(10))); CREATE TABLE vc1 PARTITION OF vc FOR VALUES IN ('a'); \
        CREATE TABLE vc2 PARTITION OF vc FOR VALUES IN ('b'); CREATE TABLE vcd PARTITION OF vc DEFAULT; INSERT INTO vc SELECT * FROM v; \
        CREATE TABLE ve (k varchar(10), v int) PARTITION BY LIST (lower(k)); CREATE TABLE ve1 PARTITION OF ve FOR VALUES IN ('a'); \
        CREATE TABLE ve2 PARTITION OF ve FOR VALUES IN ('b'); CREATE TABLE ved PARTITION OF ve DEFAULT; INSERT INTO ve SELECT * FROM v; \
        CREATE TABLE vf (k varchar(10), v int) PARTITION BY LIST (lower(k::varchar)); CREATE TABLE vf1 PARTITION OF vf FOR VALUES IN ('a'); \
        CREATE TABLE vf2 PARTITION OF vf FOR VALUES IN ('b'); CREATE TABLE vfd PARTITION OF vf DEFAULT; INSERT INTO vf SELECT * FROM v; \
        CREATE TABLE vg (k varchar(10), v int) PARTITION BY LIST (coalesce(k, 'a')); CREATE TABLE vg1 PARTITION OF vg FOR VALUES IN ('a'); \
        CREATE TABLE vg2 PARTITION OF vg FOR VALUES IN ('b'); CREATE TABLE vgd PARTITION OF vg DEFAULT; INSERT INTO vg SELECT * FROM v; \
        CREATE TABLE vh (k varchar(10), v int) PARTITION BY LIST (coalesce(k::varchar, 'a')); CREATE TABLE vh1 PARTITION OF vh FOR VALUES IN ('a'); \
        CREATE TABLE vh2 PARTITION OF vh FOR VALUES IN ('b'); CREATE TABLE vhd PARTITION OF vh DEFAULT; INSERT INTO vh SELECT * FROM v; \
        CREATE TABLE di (k dint, v int) PARTITION BY LIST (((k IS NULL)::int)); CREATE TABLE di1 PARTITION OF di FOR VALUES IN (0); \
        CREATE TABLE di2 PARTITION OF di FOR VALUES IN (1); CREATE TABLE did PARTITION OF di DEFAULT; INSERT INTO di SELECT * FROM t; \
        CREATE TABLE dc (k dtxt, v int) PARTITION BY LIST (coalesce(k, 'b')); CREATE TABLE dc1 PARTITION OF dc FOR VALUES IN ('a'); \
        CREATE TABLE dc2 PARTITION OF dc FOR VALUES IN ('b'); CREATE TABLE dcd PARTITION OF dc DEFAULT; INSERT INTO dc SELECT * FROM s; \
        CREATE TABLE tv (k text, v int) PARTITION BY LIST ((k::varchar)); CREATE TABLE tv1 PARTITION OF tv FOR VALUES IN ('a'); \
        CREATE TABLE tv2 PARTITION OF tv FOR VALUES IN ('b'); CREATE TABLE tvd PARTITION OF tv DEFAULT; INSERT INTO tv SELECT * FROM s; \
        CREATE TABLE ya (k dint, v int) PARTITION BY LIST (floor(k::int)); CREATE TABLE ya1 PARTITION OF ya FOR VALUES IN (1); \
        CREATE TABLE ya2 PARTITION OF ya FOR VALUES IN (2); CREATE TABLE yad PARTITION OF ya DEFAULT; INSERT INTO ya (k, v) SELECT * FROM t; \
        CREATE TABLE yb (k dint, v int) PARTITION BY LIST (floor(k)); CREATE TABLE yb1 PARTITION OF yb FOR VALUES IN (1); \
        CREATE TABLE yb2 PARTITION OF yb FOR VALUES IN (2); CREATE TABLE ybd PARTITION OF yb DEFAULT; INSERT INTO yb (k, v) SELECT * FROM t; \
        CREATE TABLE yc (k dint, v int) PARTITION BY LIST (((k::int * 1.0))); CREATE TABLE yc1 PARTITION OF yc FOR VALUES IN (1); \
        CREATE TABLE yc2 PARTITION OF yc FOR VALUES IN (2); CREATE TABLE ycd PARTITION OF yc DEFAULT; INSERT INTO yc (k, v) SELECT * FROM t; \
        CREATE TABLE yd (k dint, v int) PARTITION BY LIST (((k::int % 4::bigint))); CREATE TABLE yd1 PARTITION OF yd FOR VALUES IN (1); \
        CREATE TABLE yd2 PARTITION OF yd FOR VALUES IN (2); CREATE TABLE ydd PARTITION OF yd DEFAULT; INSERT INTO yd (k, v) SELECT * FROM t; \
        CREATE TABLE ye (k dint, v int) PARTITION BY LIST (((k::int::bigint))); CREATE TABLE ye1 PARTITION OF ye FOR VALUES IN (1); \
        CREATE TABLE ye2 PARTITION OF ye FOR VALUES IN (2); CREATE TABLE yed PARTITION OF ye DEFAULT; INSERT INTO ye (k, v) SELECT * FROM t; \
        CREATE TABLE yf (k varchar, v int) PARTITION BY LIST (nullif(k::text, '')); CREATE TABLE yf1 PARTITION OF yf FOR VALUES IN ('a'); \
        CREATE TABLE yf2 PARTITION OF yf FOR VALUES IN ('b'); CREATE TABLE yfd PARTITION OF yf DEFAULT; INSERT INTO yf (k, v) SELECT * FROM v; \
        CREATE TABLE yg (k varchar, v int, t text) PARTITION BY LIST (coalesce(t, k::text)); CREATE TABLE yg1 PARTITION OF yg FOR VALUES IN ('a'); \
        CREATE TABLE yg2 PARTITION OF yg FOR VALUES IN ('b'); CREATE TABLE ygd PARTITION OF yg DEFAULT; INSERT INTO yg (k, v) SELECT * FROM v; \
        CREATE TABLE yh (k varchar, v int, t text) PARTITION BY LIST (greatest(t, k::text)); CREATE TABLE yh1 PARTITION OF yh FOR VALUES IN ('a'); \
        CREATE TABLE yh2 PARTITION OF yh FOR VALUES IN ('b'); CREATE TABLE yhd PARTITION OF yh DEFAULT; INSERT INTO yh (k, v) SELECT * FROM v; \
        CREATE TABLE yi (k varchar, v int, u varchar) PARTITION BY LIST (coalesce(k::text, u::text)); CREATE TABLE yi1 PARTITION OF yi FOR VALUES IN ('a'); \
        CREATE TABLE yi2 PARTITION OF yi FOR VALUES IN ('b'); CREATE TABLE yid PARTITION OF yi DEFAULT; INSERT INTO yi (k, v) SELECT * FROM v; \
        CREATE TABLE yj (k varchar, v int, u varchar) PARTITION BY LIST (num_nulls(k::text, u)); CREATE TABLE yj1 PARTITION OF yj FOR VALUES IN (0); \
        CREATE TABLE yj2 PARTITION OF yj FOR VALUES IN (1); CREATE TABLE yjd PARTITION OF yj DEFAULT; INSERT INTO yj (k, v) SELECT * FROM v; \
        CREATE TABLE yk (k varchar, v int) PARTITION BY LIST ((k::text) COLLATE \"C\"); CREATE TABLE yk1 PARTITION OF yk FOR VALUES IN ('a'); \
        CREATE TABLE yk2 PARTITION OF yk FOR VALUES IN ('b'); CREATE TABLE ykd PARTITION OF yk DEFAULT; INSERT INTO yk (k, v) SELECT * FROM v; \
        CREATE TABLE yl (k varchar, v int) PARTITION BY LIST (k COLLATE \"C\"); CREATE TABLE yl1 PARTITION OF yl FOR VALUES IN ('a'); \
        CREATE TABLE yl2 PARTITION OF yl FOR VALUES IN ('b'); CREATE TABLE yld PARTITION OF yl DEFAULT; INSERT INTO yl (k, v) SELECT * FROM v; \
        CREATE TABLE ym (k dtxt, v int) PARTITION BY LIST (((CASE WHEN v > 0 THEN k END))); CREATE TABLE ym1 PARTITION OF ym FOR VALUES IN ('a'); \
        CREATE TABLE ym2 PARTITION OF ym FOR VALUES IN ('b'); CREATE TABLE ymd PARTITION OF ym DEFAULT; INSERT INTO ym (k, v) SELECT * FROM s; \
        CREATE TABLE yn (k text, v int, c char(3)) PARTITION BY LIST (nullif(k, c)); CREATE TABLE yn1 PARTITION OF yn FOR VALUES IN ('a'); \
        CREATE TABLE yn2 PARTITION OF yn FOR VALUES IN ('b'); CREATE TABLE ynd PARTITION OF yn DEFAULT; INSERT INTO yn (k, v) SELECT * FROM s; \
        CREATE TABLE yo (k varchar, v int) PARTITION BY LIST (((k::text::int))); CREATE TABLE yo1 PARTITION OF yo FOR VALUES IN (1); \
        CREATE TABLE yo2 PARTITION OF yo FOR VALUES IN (2); CREATE TABLE yod PARTITION OF yo DEFAULT; INSERT INTO yo (k, v) SELECT v::text, v FROM t; \
        CREATE TABLE yp (k dint, v int) PARTITION BY LIST (coalesce(k::int, 9)); CREATE TABLE yp1 PARTITION OF yp FOR VALUES IN (1); \
        CREATE TABLE yp2 PARTITION OF yp FOR VALUES IN (2); CREATE TABLE ypd PARTITION OF yp DEFAULT; INSERT INTO yp (k, v) SELECT * FROM t; \
        CREATE TABLE za (a int, b int) PARTITION BY LIST ((a > 1 AND b > 1)); CREATE TABLE za1 PARTITION OF za FOR VALUES IN (true); \
        CREATE TABLE za2 PARTITION OF za FOR VALUES IN (false); CREATE TABLE zad PARTITION OF za DEFAULT; \
        INSERT INTO za VALUES (2, 2), (2, 0), (0, 0), (NULL, 2), (2, NULL); \
        CREATE TABLE zo (a int, b int) PARTITION BY LIST ((a > 1 OR b > 1)); CREATE TABLE zo1 PARTITION OF zo FOR VALUES IN (true); \
        CREATE TABLE zo2 PARTITION OF zo FOR VALUES IN (false); CREATE TABLE zon PARTITION OF zo FOR VALUES IN (NULL); \
        INSERT INTO zo SELECT * FROM za UNION ALL SELECT NULL, 0; \
        CREATE TABLE zr (a int, b int) PARTITION BY RANGE ((a > 1 AND b > 1)); CREATE TABLE zr1 PARTITION OF zr FOR VALUES FROM (false) TO (true); \
        CREATE TABLE zr2 PARTITION OF zr FOR VALUES FROM (true) TO (MAXVALUE); CREATE TABLE zrd PARTITION OF zr DEFAULT; INSERT INTO zr SELECT * FROM za; \
        CREATE TABLE zm (a int, b int) PARTITION BY RANGE ((a > 1 OR b > 1), a); CREATE TABLE zm1 PARTITION OF zm FOR VALUES FROM (false, MINVALUE) TO (true, MINVALUE); \
        CREATE TABLE zm2 PARTITION OF zm FOR VALUES FROM (true, MINVALUE) TO (true, MAXVALUE); CREATE TABLE zmd PARTITION OF zm DEFAULT; INSERT INTO zm SELECT * FROM za",
    leaves: &[
        ("t1", "t"),
        ("t2", "t"),
        ("td", "t"),
        ("q1", "q"),
        ("q2", "q"),
        ("qd", "q"),
        ("r1", "r"),
        ("r2", "r"),
        ("rd", "r"),
        ("b1", "b"),
        ("b2", "b"),
        ("bd", "b"),
        ("g1", "g"),
        ("g2", "g"),
        ("gd", "g"),
        ("s1", "s"),
        ("s2", "s"),
        ("sd", "s"),
        ("v1", "v"),
        ("v2", "v"),
        ("vd", "v"),
        ("w1", "w"),
        ("w2", "w"),
        ("wd", "w"),
        ("h0", "h"),
        ("h1", "h"),
        ("h2", "h"),
        ("m1", "m"),
        ("m2", "m"),
        ("m3", "m"),
        ("rg1", "rg"),
        ("rg2", "rg"),
        ("rg3", "rg"),
        ("kn1", "kn"),
        ("kn2", "kn"),
        ("knd", "kn"),
        ("kt1", "kt"),
        ("kt2", "kt"),
        ("ktd", "kt"),
        ("ks1", "ks"),
        ("ks2", "ks"),
        ("ksd", "ks"),
        ("ht0", "ht"),
        ("ht1", "ht"),
        ("ht2", "ht"),
        ("rs1", "rs"),
        ("rs2", "rs"),
        ("rs3", "rs"),
        ("rm1", "rm"),
        ("rm2", "rm"),
        ("rm3", "rm"),
        ("kz1", "kz"),
        ("kz2", "kz"),
        ("kzd", "kz"),
        ("km1", "km"),
        ("km2", "km"),
        ("kmd", "km"),
        ("sp11", "sp"),
        ("sp1d", "sp"),
        ("sp2", "sp"),
        ("spd", "sp"),
        ("ku1", "ku"),
        ("ku2", "ku"),
        ("kud", "ku"),
        ("hu0", "hu"),
        ("hu1", "hu"),
        ("xl1", "xl"),
        ("xl2", "xl"),
        ("xld", "xl"),
        ("xr1", "xr"),
        ("xr2", "xr"),
        ("xrd", "xr"),
        ("xh0", "xh"),
        ("xh1", "xh"),
        ("xm1", "xm"),
        ("xm2", "xm"),
        ("xs11", "xs"),
        ("xs1d", "xs"),
        ("xs2", "xs"),
        ("de1", "de"),
        ("de2", "de"),
        ("ded", "de"),
        ("dr1", "dr"),
        ("dr2", "dr"),
        ("drd", "dr"),
        ("dk1", "dk"),
        ("dk2", "dk"),
        ("dkd", "dk"),
        ("vk1", "vk"),
        ("vk2", "vk"),
        ("vkd", "vk"),
        ("tk1", "tk"),
        ("tk2", "tk"),
        ("tkd", "tk"),
        ("ck1", "ck"),
        ("ck2", "ck"),
        ("ckd", "ck"),
        ("ik1", "ik"),
        ("ik2", "ik"),
        ("ikd", "ik"),
        ("tl1", "tl"),
        ("tl2", "tl"),
        ("tld", "tl"),
        ("cl1", "cl"),
        ("cl2", "cl"),
        ("cld", "cl"),
        ("ie1", "ie"),
        ("ie2", "ie"),
        ("ied", "ie"),
        ("xk1", "xk"),
        ("xk2", "xk"),
        ("xkd", "xk"),
        ("xe1", "xe"),
        ("xe2", "xe"),
        ("xed", "xe"),
        ("na1", "na"),
        ("na2", "na"),
        ("nad", "na"),
        ("nb1", "nb"),
        ("nb2", "nb"),
        ("nbd", "nb"),
        ("nc1", "nc"),
        ("nc2", "nc"),
        ("ncd", "nc"),
        ("ne1", "ne"),
        ("ne2", "ne"),
        ("ned", "ne"),
        ("nk1", "nk"),
        ("nk2", "nk"),
        ("nkd", "nk"),
        ("ns1", "ns"),
        ("ns2", "ns"),
        ("nsd", "ns"),
        ("nm1", "nm"),
        ("nm2", "nm"),
        ("nmd", "nm"),
        ("no1", "no"),
        ("no2", "no"),
        ("nod", "no"),
        ("va1", "va"),
        ("va2", "va"),
        ("vad", "va"),
        ("vb1", "vb"),
        ("vb2", "vb"),
        ("vbd", "vb"),
        ("vc1", "vc"),
        ("vc2", "vc"),
        ("vcd", "vc"),
        ("ve1", "ve"),
        ("ve2", "ve"),
        ("ved", "ve"),
        ("vf1", "vf"),
        ("vf2", "vf"),
        ("vfd", "vf"),
        ("vg1", "vg"),
        ("vg2", "vg"),
        ("vgd", "vg"),
        ("vh1", "vh"),
        ("vh2", "vh"),
        ("vhd", "vh"),
        ("di1", "di"),
        ("di2", "di"),
        ("did", "di"),
        ("dc1", "dc"),
        ("dc2", "dc"),
        ("dcd", "dc"),
        ("tv1", "tv"),
        ("tv2", "tv"),
        ("tvd", "tv"),
        ("ya1", "ya"),
        ("ya2", "ya"),
        ("yad", "ya"),
        ("yb1", "yb"),
        ("yb2", "yb"),
        ("ybd", "yb"),
        ("yc1", "yc"),
        ("yc2", "yc"),
        ("ycd", "yc"),
        ("yd1", "yd"),
        ("yd2", "yd"),
        ("ydd", "yd"),
        ("ye1", "ye"),
        ("ye2", "ye"),
        ("yed", "ye"),
        ("yf1", "yf"),
        ("yf2", "yf"),
        ("yfd", "yf"),
        ("yg1", "yg"),
        ("yg2", "yg"),
        ("ygd", "yg"),
        ("yh1", "yh"),
        ("yh2", "yh"),
        ("yhd", "yh"),
        ("yi1", "yi"),
        ("yi2", "yi"),
        ("yid", "yi"),
        ("yj1", "yj"),
        ("yj2", "yj"),
        ("yjd", "yj"),
        ("yk1", "yk"),
        ("yk2", "yk"),
        ("ykd", "yk"),
        ("yl1", "yl"),
        ("yl2", "yl"),
        ("yld", "yl"),
        ("ym1", "ym"),
        ("ym2", "ym"),
        ("ymd", "ym"),
        ("yn1", "yn"),
        ("yn2", "yn"),
        ("ynd", "yn"),
        ("yo1", "yo"),
        ("yo2", "yo"),
        ("yod", "yo"),
        ("yp1", "yp"),
        ("yp2", "yp"),
        ("ypd", "yp"),
        ("za1", "za"),
        ("za2", "za"),
        ("zad", "za"),
        ("zo1", "zo"),
        ("zo2", "zo"),
        ("zon", "zo"),
        ("zr1", "zr"),
        ("zr2", "zr"),
        ("zrd", "zr"),
        ("zm1", "zm"),
        ("zm2", "zm"),
        ("zmd", "zm"),
    ],
    snapshot: include_str!("partition_locks_shapes.pg18.txt"),
    path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/partition_locks_shapes.pg18.txt"),
};

/// The statements of the reviews of #420 (rounds a to d), one per line; ` | ` then the values
/// bound to the parameters, separated by `;`.
const SHAPE_STATEMENTS: &str = include_str!("partition_locks_shapes.sql");

/// The statements of a list: one per line, ` | ` then the values bound to its parameters.
fn listed_statements(list: &str) -> Vec<Stmt> {
    list.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .map(|l| match l.rsplit_once(" | ") {
            Some((sql, ps)) => Stmt { sql: sql.to_owned(), params: ps.split(';').map(|p| Some(p.to_owned())).collect() },
            None => Stmt { sql: l.to_owned(), params: Vec::new() },
        })
        .collect()
}

#[test]
fn partition_locks_match_postgres_on_reviewed_shapes() {
    differential(&SHAPES, &listed_statements(SHAPE_STATEMENTS));
}

/// Tables by the types and forms of their keys: int, text and varchar for functions of constants
/// (`i`, `j`, `tx`, `vc`, `dt`, `hi`, `m2`), boolean (`b`, `bd`, `bh`, `br`, `bx`), double precision (`f`,
/// `fr`), character (`c`, `cr`, `ch`), with a collation (`co`, `de`, `ck`, `lc`) and by an expression on a
/// varchar or a cast one (`lv`, `lx`).
const KEYS: Fixture = Fixture {
    name: "keys",
    setup: "CREATE FUNCTION my_one() RETURNS int LANGUAGE plpgsql VOLATILE AS 'BEGIN RETURN 1; END'; \
        CREATE TABLE i (k int, v int) PARTITION BY LIST (k); \
        CREATE TABLE i1 PARTITION OF i FOR VALUES IN (1); \
        CREATE TABLE i2 PARTITION OF i FOR VALUES IN (2); \
        CREATE TABLE id PARTITION OF i DEFAULT; \
        INSERT INTO i VALUES (1, 1), (2, 2), (7, 7), (NULL, 0); \
        CREATE TABLE j (k int, v int) PARTITION BY LIST (k); \
        CREATE TABLE j1 PARTITION OF j FOR VALUES IN (1); \
        CREATE TABLE j2 PARTITION OF j FOR VALUES IN (2); \
        CREATE TABLE jd PARTITION OF j DEFAULT; \
        INSERT INTO j SELECT * FROM i; \
        CREATE TABLE tx (k text, v int) PARTITION BY LIST (k); \
        CREATE TABLE tx1 PARTITION OF tx FOR VALUES IN ('a'); \
        CREATE TABLE tx2 PARTITION OF tx FOR VALUES IN ('b'); \
        CREATE TABLE txd PARTITION OF tx DEFAULT; \
        INSERT INTO tx VALUES ('a', 1), ('b', 2), ('z', 7), ('a  ', 3), (NULL, 0); \
        CREATE TABLE vc (k varchar(9), v int) PARTITION BY LIST (k); \
        CREATE TABLE vc1 PARTITION OF vc FOR VALUES IN ('a'); \
        CREATE TABLE vc2 PARTITION OF vc FOR VALUES IN ('b'); \
        CREATE TABLE vcd PARTITION OF vc DEFAULT; \
        INSERT INTO vc SELECT * FROM tx; \
        CREATE TABLE dt (k date, v int) PARTITION BY RANGE (k); \
        CREATE TABLE dt1 PARTITION OF dt FOR VALUES FROM ('2024-01-01') TO ('2025-01-01'); \
        CREATE TABLE dt2 PARTITION OF dt FOR VALUES FROM ('2025-01-01') TO ('2026-01-01'); \
        CREATE TABLE dtd PARTITION OF dt DEFAULT; \
        INSERT INTO dt VALUES ('2024-01-01', 1), ('2025-01-01', 2), (NULL, 0); \
        CREATE TABLE hi (k int, v int) PARTITION BY HASH (k); \
        CREATE TABLE hi0 PARTITION OF hi FOR VALUES WITH (MODULUS 3, REMAINDER 0); \
        CREATE TABLE hi1 PARTITION OF hi FOR VALUES WITH (MODULUS 3, REMAINDER 1); \
        CREATE TABLE hi2 PARTITION OF hi FOR VALUES WITH (MODULUS 3, REMAINDER 2); \
        INSERT INTO hi SELECT k, k FROM generate_series(0, 5) k; \
        CREATE TABLE m2 (a int, b text, v int) PARTITION BY RANGE (a, b); \
        CREATE TABLE m21 PARTITION OF m2 FOR VALUES FROM (0, 'a') TO (1, 'm'); \
        CREATE TABLE m22 PARTITION OF m2 FOR VALUES FROM (1, 'm') TO (2, 'a'); \
        CREATE TABLE m2d PARTITION OF m2 DEFAULT; \
        INSERT INTO m2 VALUES (1, 'n', 1), (1, 'c', 2), (5, 'z', 3); \
        CREATE TABLE b (k bool, v int) PARTITION BY LIST (k); \
        CREATE TABLE bt PARTITION OF b FOR VALUES IN (true); \
        CREATE TABLE bf PARTITION OF b FOR VALUES IN (false); \
        CREATE TABLE bn PARTITION OF b FOR VALUES IN (NULL); \
        INSERT INTO b VALUES (true, 1), (false, 2), (NULL, 0); \
        CREATE TABLE bd (k bool, v int) PARTITION BY LIST (k); \
        CREATE TABLE bd1 PARTITION OF bd FOR VALUES IN (true); \
        CREATE TABLE bdd PARTITION OF bd DEFAULT; \
        INSERT INTO bd SELECT * FROM b; \
        CREATE TABLE bh (k bool, v int) PARTITION BY HASH (k); \
        CREATE TABLE bh0 PARTITION OF bh FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
        CREATE TABLE bh1 PARTITION OF bh FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
        INSERT INTO bh SELECT * FROM b; \
        CREATE TABLE br (k bool, n int, v int) PARTITION BY RANGE (k, n); \
        CREATE TABLE br1 PARTITION OF br FOR VALUES FROM (false, 0) TO (false, 9); \
        CREATE TABLE br2 PARTITION OF br FOR VALUES FROM (true, 0) TO (true, 9); \
        CREATE TABLE brd PARTITION OF br DEFAULT; \
        INSERT INTO br VALUES (true, 1, 1), (false, 6, 2), (NULL, 1, 3), (true, 99, 4); \
        CREATE TABLE bx (a int) PARTITION BY LIST ((a > 5)); \
        CREATE TABLE bx1 PARTITION OF bx FOR VALUES IN (true); \
        CREATE TABLE bx2 PARTITION OF bx FOR VALUES IN (false); \
        CREATE TABLE bxd PARTITION OF bx DEFAULT; \
        INSERT INTO bx VALUES (1), (9), (NULL); \
        CREATE TABLE f (k float8, v int) PARTITION BY LIST (k); \
        CREATE TABLE f1 PARTITION OF f FOR VALUES IN (0, 1); \
        CREATE TABLE f2 PARTITION OF f FOR VALUES IN (2.5); \
        CREATE TABLE fd PARTITION OF f DEFAULT; \
        INSERT INTO f VALUES (0, 0), (1, 1), (2.5, 2), (2, 3), ('NaN', 4), (NULL, 5); \
        CREATE TABLE fr (k float8, v int) PARTITION BY RANGE (k); \
        CREATE TABLE fr1 PARTITION OF fr FOR VALUES FROM (MINVALUE) TO (1.5); \
        CREATE TABLE fr2 PARTITION OF fr FOR VALUES FROM (1.5) TO (10); \
        CREATE TABLE fr3 PARTITION OF fr FOR VALUES FROM (10) TO (MAXVALUE); \
        INSERT INTO fr VALUES (0.1::float8 + 0.2::float8, 1), (0.3, 1), (1, 1), (1.5, 2), (2.5, 2), (1e300, 3); \
        CREATE TABLE c (k char(3), v int) PARTITION BY LIST (k); \
        CREATE TABLE c1 PARTITION OF c FOR VALUES IN ('a'); \
        CREATE TABLE c2 PARTITION OF c FOR VALUES IN ('b'); \
        CREATE TABLE cd PARTITION OF c DEFAULT; \
        INSERT INTO c VALUES ('a', 1), ('b', 2), ('z', 7), (NULL, 0); \
        CREATE TABLE cr (k char(3), v int) PARTITION BY RANGE (k); \
        CREATE TABLE cr1 PARTITION OF cr FOR VALUES FROM (MINVALUE) TO ('m'); \
        CREATE TABLE cr2 PARTITION OF cr FOR VALUES FROM ('m') TO (MAXVALUE); \
        INSERT INTO cr VALUES ('a', 1), ('m', 2), (E'm\\t', 3), ('z', 4); \
        CREATE TABLE ch (k char(3), v int) PARTITION BY HASH (k); \
        CREATE TABLE ch0 PARTITION OF ch FOR VALUES WITH (MODULUS 3, REMAINDER 0); \
        CREATE TABLE ch1 PARTITION OF ch FOR VALUES WITH (MODULUS 3, REMAINDER 1); \
        CREATE TABLE ch2 PARTITION OF ch FOR VALUES WITH (MODULUS 3, REMAINDER 2); \
        INSERT INTO ch SELECT * FROM c; \
        CREATE TABLE co (k text COLLATE \"C\", v int) PARTITION BY RANGE (k); \
        CREATE TABLE co1 PARTITION OF co FOR VALUES FROM ('a') TO ('m'); \
        CREATE TABLE co2 PARTITION OF co FOR VALUES FROM ('m') TO ('z'); \
        CREATE TABLE cod PARTITION OF co DEFAULT; \
        INSERT INTO co VALUES ('b', 1), ('n', 2), ('B', 3), (NULL, 0); \
        CREATE TABLE de (k text COLLATE \"de-x-icu\", v int) PARTITION BY RANGE (k); \
        CREATE TABLE de1 PARTITION OF de FOR VALUES FROM ('a') TO ('b'); \
        CREATE TABLE de2 PARTITION OF de FOR VALUES FROM ('b') TO ('c'); \
        CREATE TABLE ded PARTITION OF de DEFAULT; \
        INSERT INTO de VALUES ('a', 1), ('A', 2), ('b', 3), ('B', 4), ('z', 5); \
        CREATE TABLE ck (k text, v int) PARTITION BY LIST (k COLLATE \"C\"); \
        CREATE TABLE ck1 PARTITION OF ck FOR VALUES IN ('a'); \
        CREATE TABLE ck2 PARTITION OF ck FOR VALUES IN ('b'); \
        CREATE TABLE ckd PARTITION OF ck DEFAULT; \
        INSERT INTO ck SELECT * FROM tx; \
        CREATE TABLE lc (k text COLLATE \"C\", v int) PARTITION BY LIST (lower(k)); \
        CREATE TABLE lc1 PARTITION OF lc FOR VALUES IN ('a'); \
        CREATE TABLE lc2 PARTITION OF lc FOR VALUES IN ('b'); \
        CREATE TABLE lcd PARTITION OF lc DEFAULT; \
        INSERT INTO lc VALUES ('A', 1), ('b', 2); \
        CREATE TABLE lv (k varchar, v int) PARTITION BY LIST (lower(k)); \
        CREATE TABLE lv1 PARTITION OF lv FOR VALUES IN ('a'); \
        CREATE TABLE lv2 PARTITION OF lv FOR VALUES IN ('b'); \
        CREATE TABLE lvd PARTITION OF lv DEFAULT; \
        INSERT INTO lv VALUES ('A', 1), ('b', 2), ('z', 3); \
        CREATE TABLE lx (k text, v int) PARTITION BY LIST (lower(k::text)); \
        CREATE TABLE lx1 PARTITION OF lx FOR VALUES IN ('a'); \
        CREATE TABLE lx2 PARTITION OF lx FOR VALUES IN ('b'); \
        CREATE TABLE lxd PARTITION OF lx DEFAULT; \
        INSERT INTO lx VALUES ('A', 1), ('b', 2), ('z', 3)",
    leaves: &[
        ("i1", "i"),
        ("i2", "i"),
        ("id", "i"),
        ("j1", "j"),
        ("j2", "j"),
        ("jd", "j"),
        ("tx1", "tx"),
        ("tx2", "tx"),
        ("txd", "tx"),
        ("vc1", "vc"),
        ("vc2", "vc"),
        ("vcd", "vc"),
        ("dt1", "dt"),
        ("dt2", "dt"),
        ("dtd", "dt"),
        ("hi0", "hi"),
        ("hi1", "hi"),
        ("hi2", "hi"),
        ("m21", "m2"),
        ("m22", "m2"),
        ("m2d", "m2"),
        ("bt", "b"),
        ("bf", "b"),
        ("bn", "b"),
        ("bd1", "bd"),
        ("bdd", "bd"),
        ("bh0", "bh"),
        ("bh1", "bh"),
        ("br1", "br"),
        ("br2", "br"),
        ("brd", "br"),
        ("bx1", "bx"),
        ("bx2", "bx"),
        ("bxd", "bx"),
        ("f1", "f"),
        ("f2", "f"),
        ("fd", "f"),
        ("fr1", "fr"),
        ("fr2", "fr"),
        ("fr3", "fr"),
        ("c1", "c"),
        ("c2", "c"),
        ("cd", "c"),
        ("cr1", "cr"),
        ("cr2", "cr"),
        ("ch0", "ch"),
        ("ch1", "ch"),
        ("ch2", "ch"),
        ("co1", "co"),
        ("co2", "co"),
        ("cod", "co"),
        ("de1", "de"),
        ("de2", "de"),
        ("ded", "de"),
        ("ck1", "ck"),
        ("ck2", "ck"),
        ("ckd", "ck"),
        ("lc1", "lc"),
        ("lc2", "lc"),
        ("lcd", "lc"),
        ("lv1", "lv"),
        ("lv2", "lv"),
        ("lvd", "lv"),
        ("lx1", "lx"),
        ("lx2", "lx"),
        ("lxd", "lx"),
    ],
    snapshot: include_str!("partition_locks_keys.pg18.txt"),
    path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/partition_locks_keys.pg18.txt"),
};

#[test]
fn partition_locks_match_postgres_on_key_types() {
    differential(&KEYS, &listed_statements(include_str!("partition_locks_keys.sql")));
}

/// Tables for constants carried through expressions, for joins the planner removes and for `real`
/// keys: by an expression (`xl`, `xr`, `xc`, `vt`), by a column with a unique index on it (`u`, `w`,
/// `ut`, `ir`, `h1u`), with one that proves nothing (`uc` deferrable, `px` partial) and with none (`i`,
/// `s`, `b`, `kv`), by `real` (`rr`, `rs`) and double precision (`f8`), plain ones (`p`, `pt`) and a view (`pv`).
const EXPRESSIONS: Fixture = Fixture {
    name: "expressions",
    setup: "CREATE TABLE rr (k real, v int) PARTITION BY LIST (k); \
        CREATE TABLE rr1 PARTITION OF rr FOR VALUES IN (1.5); \
        CREATE TABLE rr2 PARTITION OF rr FOR VALUES IN (0.1); \
        CREATE TABLE rrd PARTITION OF rr DEFAULT; \
        CREATE TABLE f8 (k float8, v int) PARTITION BY RANGE (k); \
        CREATE TABLE f81 PARTITION OF f8 FOR VALUES FROM (MINVALUE) TO (1); \
        CREATE TABLE f82 PARTITION OF f8 FOR VALUES FROM (1) TO (MAXVALUE); \
        CREATE TABLE xl (k text, v int) PARTITION BY LIST (lower(k)); \
        CREATE TABLE xl1 PARTITION OF xl FOR VALUES IN ('a'); \
        CREATE TABLE xld PARTITION OF xl DEFAULT; \
        CREATE TABLE s (k text, v int) PARTITION BY LIST (k); \
        CREATE TABLE s1 PARTITION OF s FOR VALUES IN ('a'); \
        CREATE TABLE sd PARTITION OF s DEFAULT; \
        CREATE TABLE xr (a int, b int, v int) PARTITION BY RANGE ((a + b)); \
        CREATE TABLE xr1 PARTITION OF xr FOR VALUES FROM (0) TO (10); \
        CREATE TABLE xrd PARTITION OF xr DEFAULT; \
        CREATE TABLE i (k int, v int) PARTITION BY LIST (k); \
        CREATE TABLE i1 PARTITION OF i FOR VALUES IN (1); \
        CREATE TABLE id PARTITION OF i DEFAULT; \
        CREATE TABLE u (k int primary key, v int) PARTITION BY LIST (k); \
        CREATE TABLE u1 PARTITION OF u FOR VALUES IN (1); \
        CREATE TABLE ud PARTITION OF u DEFAULT; \
        CREATE TABLE w (k int, z int, v int, unique (k,z)) PARTITION BY LIST (k); \
        CREATE TABLE w1 PARTITION OF w FOR VALUES IN (1); \
        CREATE TABLE wd PARTITION OF w DEFAULT; \
        CREATE TABLE p (k int, v int); \
        CREATE TABLE uc (k text, v int, unique (k) deferrable) PARTITION BY LIST (k); \
        CREATE TABLE uc1 PARTITION OF uc FOR VALUES IN ('a'); \
        CREATE TABLE ucd PARTITION OF uc DEFAULT; \
        CREATE TABLE ut (k text primary key, v int) PARTITION BY LIST (k); \
        CREATE TABLE ut1 PARTITION OF ut FOR VALUES IN ('a'); \
        CREATE TABLE utd PARTITION OF ut DEFAULT; \
        CREATE TABLE pt (k text, c text collate \"C\", n numeric); \
        CREATE VIEW pv AS SELECT p.k, p.v FROM p LEFT JOIN u ON u.k = p.k; \
        INSERT INTO i VALUES (1,1),(2,1),(3,0),(NULL,2); \
        INSERT INTO u VALUES (1,1),(2,1),(3,0); \
        INSERT INTO w VALUES (1,1,1),(1,2,2),(2,1,3),(3,0,1); \
        INSERT INTO p VALUES (1,1),(2,0),(3,3),(NULL,1),(1,NULL); \
        INSERT INTO xr VALUES (1,0,1),(1,1,2),(0,NULL,3),(10,2,0),(NULL,1,1),(2,1,1); \
        INSERT INTO xl VALUES ('A',1),('b',2),(NULL,3),('a',1); \
        INSERT INTO s VALUES ('a',1),('b',2),(NULL,0); \
        INSERT INTO ut VALUES ('a',1),('b',2),('c',0); \
        CREATE TABLE xc (a int, b int, v int) PARTITION BY LIST (coalesce(a, 1)); \
        CREATE TABLE xc1 PARTITION OF xc FOR VALUES IN (1); \
        CREATE TABLE xcd PARTITION OF xc DEFAULT; \
        INSERT INTO xc VALUES (1,1,1),(NULL,1,2),(2,1,1),(3,3,3); \
        CREATE TABLE vt (k varchar, v int) PARTITION BY LIST (upper(k)); \
        CREATE TABLE vt1 PARTITION OF vt FOR VALUES IN ('A'); \
        CREATE TABLE vtd PARTITION OF vt DEFAULT; \
        INSERT INTO vt VALUES ('a',1),('b',1),(NULL,1); \
        CREATE TABLE ir (k int unique, v int) PARTITION BY RANGE (k); \
        CREATE TABLE ir1 PARTITION OF ir FOR VALUES FROM (MINVALUE) TO (2); \
        CREATE TABLE ir2 PARTITION OF ir FOR VALUES FROM (2) TO (MAXVALUE); \
        INSERT INTO ir VALUES (1,1),(2,2),(3,0); \
        CREATE TABLE rs (k real, v int) PARTITION BY RANGE (k); \
        CREATE TABLE rs1 PARTITION OF rs FOR VALUES FROM (MINVALUE) TO (0.1); \
        CREATE TABLE rs2 PARTITION OF rs FOR VALUES FROM (0.1) TO (1.5); \
        CREATE TABLE rs3 PARTITION OF rs FOR VALUES FROM (1.5) TO (MAXVALUE); \
        INSERT INTO rs VALUES (0, 1), (0.1, 2), (1.5, 3), ('NaN', 4); \
        INSERT INTO rr VALUES (1.5, 1), (0.1, 2), (7, 3), (NULL, 0); \
        INSERT INTO pt VALUES ('a', 'a', 1), ('b', 'b', 2); \
        CREATE TABLE b (k bigint, v int) PARTITION BY LIST (k); \
        CREATE TABLE b1 PARTITION OF b FOR VALUES IN (1); \
        CREATE TABLE bd PARTITION OF b DEFAULT; \
        INSERT INTO b VALUES (1, 1), (2, 2); \
        CREATE TABLE h1u (k int PRIMARY KEY, v int) PARTITION BY HASH (k); \
        CREATE TABLE h1u0 PARTITION OF h1u FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
        CREATE TABLE h1u1 PARTITION OF h1u FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
        INSERT INTO h1u VALUES (1, 1), (2, 2), (3, 3); \
        CREATE TABLE px (k int, v int) PARTITION BY LIST (k); \
        CREATE TABLE px1 PARTITION OF px FOR VALUES IN (1); \
        CREATE TABLE pxd PARTITION OF px DEFAULT; \
        CREATE UNIQUE INDEX ON px (k) WHERE v > 0; \
        INSERT INTO px VALUES (1, 1), (2, 2); \
        CREATE TABLE kv (k text, v int) PARTITION BY LIST (k); \
        CREATE TABLE kv1 PARTITION OF kv FOR VALUES IN ('a'); \
        CREATE TABLE kvd PARTITION OF kv DEFAULT; \
        INSERT INTO kv VALUES ('a', 1), ('b', 2)",
    leaves: &[
        ("rr1", "rr"),
        ("rr2", "rr"),
        ("rrd", "rr"),
        ("f81", "f8"),
        ("f82", "f8"),
        ("xl1", "xl"),
        ("xld", "xl"),
        ("s1", "s"),
        ("sd", "s"),
        ("xr1", "xr"),
        ("xrd", "xr"),
        ("i1", "i"),
        ("id", "i"),
        ("u1", "u"),
        ("ud", "u"),
        ("w1", "w"),
        ("wd", "w"),
        ("uc1", "uc"),
        ("ucd", "uc"),
        ("ut1", "ut"),
        ("utd", "ut"),
        ("xc1", "xc"),
        ("xcd", "xc"),
        ("vt1", "vt"),
        ("vtd", "vt"),
        ("ir1", "ir"),
        ("ir2", "ir"),
        ("rs1", "rs"),
        ("rs2", "rs"),
        ("rs3", "rs"),
        ("b1", "b"),
        ("bd", "b"),
        ("h1u0", "h1u"),
        ("h1u1", "h1u"),
        ("px1", "px"),
        ("pxd", "px"),
        ("kv1", "kv"),
        ("kvd", "kv"),
    ],
    snapshot: include_str!("partition_locks_expressions.pg18.txt"),
    path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/partition_locks_expressions.pg18.txt"),
};

#[test]
fn partition_locks_match_postgres_on_expressions_and_removed_joins() {
    differential(&EXPRESSIONS, &listed_statements(include_str!("partition_locks_expressions.sql")));
}

/// The generated joins' tables: `t` by list with a NULL partition, `u` by range, `s` by list
/// with sub-partitions, `h` hashed, `m` by range of two columns, `hm` hashed on two, list
/// tables over bigint, smallint, a domain over int, numeric and int (`b`, `g`, `dm`, `nm`,
/// `r`), and plain `p` and `pa` (with an array).
const JOINS: Fixture = Fixture {
    name: "joins",
    setup: "CREATE DOMAIN dint AS int; \
        CREATE TABLE b (k bigint, v int) PARTITION BY LIST (k); CREATE TABLE b1 PARTITION OF b FOR VALUES IN (1, 2); \
        CREATE TABLE b2 PARTITION OF b FOR VALUES IN (3); CREATE TABLE bd PARTITION OF b DEFAULT; \
        INSERT INTO b SELECT k::bigint, k * 10 FROM (VALUES (1), (2), (3), (4), (5), (NULL)) x(k); \
        CREATE TABLE g (k smallint, v int) PARTITION BY LIST (k); CREATE TABLE g1 PARTITION OF g FOR VALUES IN (1, 2); \
        CREATE TABLE g2 PARTITION OF g FOR VALUES IN (3); CREATE TABLE gd PARTITION OF g DEFAULT; \
        INSERT INTO g SELECT k::smallint, k * 10 FROM (VALUES (1), (2), (3), (4), (5), (NULL)) x(k); \
        CREATE TABLE dm (k dint, v int) PARTITION BY LIST (k); CREATE TABLE dm1 PARTITION OF dm FOR VALUES IN (1, 2); \
        CREATE TABLE dm2 PARTITION OF dm FOR VALUES IN (3); CREATE TABLE dmd PARTITION OF dm DEFAULT; \
        INSERT INTO dm SELECT k::dint, k * 10 FROM (VALUES (1), (2), (3), (4), (5), (NULL)) x(k); \
        CREATE TABLE nm (k numeric, v int) PARTITION BY LIST (k); CREATE TABLE nm1 PARTITION OF nm FOR VALUES IN (1, 2); \
        CREATE TABLE nm2 PARTITION OF nm FOR VALUES IN (3); CREATE TABLE nmd PARTITION OF nm DEFAULT; \
        INSERT INTO nm SELECT k::numeric, k * 10 FROM (VALUES (1), (2), (3), (4), (5), (NULL)) x(k); \
        CREATE TABLE r (k int, v int) PARTITION BY LIST (k); CREATE TABLE r1 PARTITION OF r FOR VALUES IN (1, 2); \
        CREATE TABLE r2 PARTITION OF r FOR VALUES IN (3); CREATE TABLE rd PARTITION OF r DEFAULT; \
        INSERT INTO r SELECT k, k * 10 FROM (VALUES (1), (2), (3), (4), (5), (NULL)) x(k); \
        CREATE TABLE t (k int, v int) PARTITION BY LIST (k); CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1, 2); \
        CREATE TABLE t2 PARTITION OF t FOR VALUES IN (3); CREATE TABLE tn PARTITION OF t FOR VALUES IN (NULL); \
        CREATE TABLE td PARTITION OF t DEFAULT; \
        CREATE TABLE u (k int, w int) PARTITION BY RANGE (k); CREATE TABLE u1 PARTITION OF u FOR VALUES FROM (MINVALUE) TO (2); \
        CREATE TABLE u2 PARTITION OF u FOR VALUES FROM (2) TO (4); CREATE TABLE ud PARTITION OF u DEFAULT; \
        CREATE TABLE s (a int, k int, x int) PARTITION BY LIST (a); \
        CREATE TABLE s1 PARTITION OF s FOR VALUES IN (1) PARTITION BY RANGE (k); \
        CREATE TABLE s11 PARTITION OF s1 FOR VALUES FROM (MINVALUE) TO (3); CREATE TABLE s1d PARTITION OF s1 DEFAULT; \
        CREATE TABLE s2 PARTITION OF s FOR VALUES IN (2, NULL); \
        CREATE TABLE sd PARTITION OF s DEFAULT PARTITION BY LIST (k); \
        CREATE TABLE sd1 PARTITION OF sd FOR VALUES IN (1, 2); CREATE TABLE sdd PARTITION OF sd DEFAULT; \
        CREATE TABLE p (k int, y int); \
        INSERT INTO t SELECT k, k * 10 FROM (VALUES (1), (2), (3), (4), (5), (NULL)) x(k); INSERT INTO t VALUES (1, 11), (3, 31), (NULL, 0); \
        INSERT INTO u SELECT k, k FROM (VALUES (0), (1), (2), (3), (4), (5), (NULL)) x(k); INSERT INTO u VALUES (2, 22), (NULL, 99); \
        INSERT INTO s SELECT a, k, a * 10 + coalesce(k, 0) FROM (VALUES (1), (2), (3), (NULL)) x(a), (VALUES (0), (1), (2), (3), (4), (NULL)) y(k); \
        INSERT INTO p VALUES (1, 1), (2, 2), (3, 3), (4, 4), (NULL, 5); \
        CREATE TABLE h (k int, z int) PARTITION BY HASH (k); \
        CREATE TABLE h0 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 0); \
        CREATE TABLE h1 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 1); \
        CREATE TABLE h2 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 2); \
        INSERT INTO h SELECT k, k FROM (VALUES (0), (1), (2), (3), (4), (5), (NULL)) x(k); \
        CREATE TABLE m (a int, k int, y int) PARTITION BY RANGE (a, k); \
        CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (MINVALUE, MINVALUE) TO (1, 2); \
        CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (1, 2) TO (3, MINVALUE); \
        CREATE TABLE m3 PARTITION OF m FOR VALUES FROM (3, MINVALUE) TO (MAXVALUE, MAXVALUE); \
        CREATE TABLE md PARTITION OF m DEFAULT; \
        INSERT INTO m SELECT a, k, a * 10 + coalesce(k, 0) FROM (VALUES (0), (1), (2), (3), (NULL)) x(a), (VALUES (0), (1), (2), (3), (NULL)) y(k); \
        CREATE TABLE hm (a int, k int, y int) PARTITION BY HASH (a, k); \
        CREATE TABLE hm0 PARTITION OF hm FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
        CREATE TABLE hm1 PARTITION OF hm FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
        INSERT INTO hm SELECT a, k, 0 FROM (VALUES (0), (1), (2), (NULL)) x(a), (VALUES (0), (1), (2), (3), (NULL)) y(k); \
        CREATE TABLE pa (k int, arr int[]); INSERT INTO pa VALUES (1, '{1}'), (2, '{}'), (3, NULL), (NULL, '{2}')",
    leaves: &[
        ("b1", "b"),
        ("b2", "b"),
        ("bd", "b"),
        ("g1", "g"),
        ("g2", "g"),
        ("gd", "g"),
        ("dm1", "dm"),
        ("dm2", "dm"),
        ("dmd", "dm"),
        ("nm1", "nm"),
        ("nm2", "nm"),
        ("nmd", "nm"),
        ("r1", "r"),
        ("r2", "r"),
        ("rd", "r"),
        ("t1", "t"),
        ("t2", "t"),
        ("tn", "t"),
        ("td", "t"),
        ("u1", "u"),
        ("u2", "u"),
        ("ud", "u"),
        ("s11", "s"),
        ("s1d", "s"),
        ("s2", "s"),
        ("sd1", "s"),
        ("sdd", "s"),
        ("h0", "h"),
        ("h1", "h"),
        ("h2", "h"),
        ("m1", "m"),
        ("m2", "m"),
        ("m3", "m"),
        ("md", "m"),
        ("hm0", "hm"),
        ("hm1", "hm"),
    ],
    snapshot: include_str!("partition_locks_joins.pg18.txt"),
    path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/partition_locks_joins.pg18.txt"),
};

/// Statements generated per mode (constants, bound parameters).
const GENERATED: usize = 200;

/// A generated statement with its values marked: rendered with them as constants, or bound.
struct Template {
    rng: Rng,
    parts: Vec<Part>,
}

enum Part {
    Text(String),
    /// A value: its literal, and whether it may be bound (not inside an array literal).
    Value(&'static str, bool),
}

const VALS: &[&str] = &["0", "1", "2", "3", "4", "5", "NULL"];

impl Template {
    fn text(&mut self, s: &str) {
        self.parts.push(Part::Text(s.to_owned()));
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.rng.below(of.len())]
    }

    fn value(&mut self, bind: bool) {
        let v = self.pick(VALS);
        self.parts.push(Part::Value(v, bind));
    }

    fn values(&mut self, n: usize, bind: bool) {
        for i in 0..n {
            if i > 0 {
                self.text(", ");
            }
            self.value(bind);
        }
    }

    fn atom(&mut self, cols: &[String]) {
        let c = cols[self.rng.below(cols.len())].clone();
        let x = self.rng.below(100);
        match x {
            0..=7 => self.text(&format!("{c} IS NULL")),
            8..=13 => self.text(&format!("{c} IS NOT NULL")),
            14..=24 => {
                self.text(&format!("{c} IN ("));
                let n = 1 + self.rng.below(3);
                self.values(n, true);
                self.text(")");
            }
            25..=31 => {
                self.text(&format!("{c} NOT IN ("));
                let n = 1 + self.rng.below(3);
                self.values(n, true);
                self.text(")");
            }
            32..=37 => {
                self.text(&format!("{c} BETWEEN "));
                self.value(true);
                self.text(" AND ");
                self.value(true);
            }
            38..=43 => {
                let op = self.pick(&["=", "<>", "<"]);
                self.text(&format!("{c} {op} ANY (ARRAY["));
                let n = self.rng.below(4);
                self.values(n, false);
                self.text("]::int[])");
            }
            44..=47 => {
                let form = self.rng.below(3);
                let (pre, post) =
                    [(format!("{c} <> ALL ("), ")"), (format!("NOT ({c} = ANY ("), "))"), (format!("NOT ({c} <> ALL ("), "))")][form]
                        .clone();
                self.text(&pre);
                match self.rng.below(5) {
                    0 => self.text("'{}'::int[]"),
                    1 => self.text("ARRAY[]::int[]"),
                    2 => {
                        let v = self.pick(VALS);
                        self.text(&format!("'{{{v}}}'::int[]"));
                    }
                    3 => {
                        self.text("ARRAY[");
                        self.value(false);
                        self.text("]::int[]");
                    }
                    _ => self.text("ARRAY[NULL]::int[]"),
                }
                self.text(post);
            }
            48..=51 => match self.rng.below(3) {
                0 => self.text(&format!("({c} || ARRAY[0]) IS NOT NULL")),
                1 => {
                    self.text(&format!("({c}::text || "));
                    self.value(false);
                    self.text(") IS NOT NULL");
                }
                _ => {
                    self.text(&format!("coalesce({c}, "));
                    self.value(true);
                    self.text(") = ");
                    self.value(true);
                }
            },
            52..=56 => {
                self.text(&format!("{c} IS DISTINCT FROM "));
                self.value(true);
            }
            _ => {
                let op = self.pick(&["=", "=", "<>", "<", "<=", ">", ">="]);
                self.text(&format!("{c} {op} "));
                self.value(true);
            }
        }
    }

    fn tree(&mut self, cols: &[String], depth: usize) {
        let r = self.rng.below(100);
        if depth < 2 && r < 20 {
            self.text("(");
            self.tree(cols, depth + 1);
            self.text(" AND ");
            self.tree(cols, depth + 1);
            self.text(")");
        } else if depth < 2 && r < 35 {
            self.text("(");
            self.tree(cols, depth + 1);
            self.text(" OR ");
            self.tree(cols, depth + 1);
            self.text(")");
        } else if depth < 2 && r < 45 {
            self.text("NOT (");
            self.tree(cols, depth + 1);
            self.text(")");
        } else {
            self.atom(cols);
        }
    }

    /// A FROM list and the columns its conditions compare.
    fn from(&mut self) -> (String, Vec<String>) {
        let kinds = ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"];
        let typed = ["t", "b", "g", "dm", "nm", "r", "u"];
        let k = |me: &mut Self| me.pick(&kinds);
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
        if self.rng.chance(50) {
            let a = self.pick(&typed);
            let mut b = self.pick(&typed);
            while b == a {
                b = self.pick(&typed);
            }
            let mut c = self.pick(&typed);
            while c == a || c == b {
                c = self.pick(&typed);
            }
            let (ak, bk, ck) = (format!("{a}.k"), format!("{b}.k"), format!("{c}.k"));
            return match self.rng.below(100) {
                0..=29 => (format!("{a} {} {b} USING (k)", k(self)), s(&["k", &ak, &bk])),
                30..=54 => {
                    let (k1, k2) = (k(self), k(self));
                    (format!("({a} {k1} {b} USING (k)) {k2} {c} USING (k)"), s(&["k", &ak, &bk, &ck]))
                }
                55..=69 => {
                    let (k1, k2) = (k(self), k(self));
                    (format!("{c} {k1} ({a} {k2} {b} USING (k)) USING (k)"), s(&["k", &ak, &bk, &ck]))
                }
                70..=84 => {
                    let on = if self.rng.chance(50) { format!("{ak} = {bk}") } else { format!("{bk} = {ak}") };
                    let cols = s(&[&format!("coalesce({ak}, {bk})"), &format!("coalesce({bk}, {ak})"), &ak, &bk]);
                    (format!("{a} {} {b} ON {on}", k(self)), cols)
                }
                _ => {
                    let kind = self.pick(&["LEFT JOIN", "JOIN", "FULL JOIN"]);
                    (format!("pa {kind} {a} ON {ak} = pa.k"), s(&[&ak, "pa.k"]))
                }
            };
        }
        match self.rng.below(100) {
            0..=11 => {
                let (k1, k2) = (k(self), k(self));
                (format!("t {k1} h ON h.k = t.k {k2} m ON m.k = h.k"), s(&["t.k", "h.k", "m.k", "m.a", "t.v"]))
            }
            12..=21 => {
                let (k1, k2) = (k(self), k(self));
                (format!("t {k1} u USING (k) {k2} h USING (k)"), s(&["k", "t.k", "u.k", "h.k"]))
            }
            22..=29 => (format!("(t FULL JOIN u USING (k)) {} h USING (k)", k(self)), s(&["k", "t.k", "u.k", "h.k"])),
            30..=41 => {
                let extra = self.pick(&["", " AND m.a = t.v", " AND m.a = 1"]);
                (format!("m {} t ON m.k = t.k{extra}", k(self)), s(&["m.k", "m.a", "t.k", "t.v"]))
            }
            42..=51 => {
                let extra = self.pick(&["", " AND hm.a = h.z", " AND hm.a = 1"]);
                (format!("h {} hm ON hm.k = h.k{extra}", k(self)), s(&["h.k", "hm.k", "hm.a", "h.z"]))
            }
            52..=61 => {
                let (k1, k2) = (k(self), k(self));
                (format!("t {k1} m ON m.a = t.k {k2} hm ON hm.a = m.a AND hm.k = m.k"), s(&["t.k", "m.a", "m.k", "hm.a", "hm.k"]))
            }
            62..=71 => ("t, h, u".to_owned(), s(&["t.k", "h.k", "u.k"])),
            72..=81 => {
                let (k1, k2) = (k(self), k(self));
                (format!("t {k1} (h {k2} u ON u.k = h.k) ON h.k = t.k"), s(&["t.k", "h.k", "u.k"]))
            }
            _ => (format!("m {} hm USING (a, k)", k(self)), s(&["a", "k", "m.a", "m.k", "hm.a", "hm.k"])),
        }
    }

    /// One statement: a SELECT, a DELETE ... USING or UPDATE ... FROM, or an UPDATE of a key.
    fn statement(&mut self) {
        match self.pick(&["sel", "sel", "del", "upd", "key"]) {
            "sel" => {
                let (from, cols) = self.from();
                self.text(&format!("SELECT * FROM {from} WHERE "));
                if from == "t, h, u" {
                    self.text("t.k = h.k AND h.k = u.k AND ");
                }
                self.tree(&cols, 0);
            }
            kind @ ("del" | "upd") => {
                let other = self.pick(&["u", "u, s", "u JOIN s ON s.k = u.k", "u LEFT JOIN s ON s.k = u.k AND s.a = 1"]);
                let mut cols = vec!["t.k".to_owned(), "u.k".to_owned()];
                if other.contains('s') {
                    cols.extend(["s.k".to_owned(), "s.a".to_owned()]);
                }
                if kind == "del" {
                    self.text(&format!("DELETE FROM t USING {other} WHERE "));
                } else {
                    self.text(&format!("UPDATE t SET v = t.v FROM {other} WHERE "));
                }
                if self.rng.chance(70) {
                    self.text("t.k = u.k AND ");
                }
                self.tree(&cols, 0);
                self.text(" RETURNING t.tableoid::regclass::text, t.*");
            }
            _ if self.rng.chance(50) => {
                let newk = self.pick(&["k + 1", "k - 1", "3", "4", "NULL", "2", "k * 2"]);
                self.text(&format!("UPDATE t SET k = {newk} WHERE "));
                self.tree(&["k".to_owned(), "t.k".to_owned(), "v".to_owned()], 0);
                self.text(" RETURNING tableoid::regclass::text, k, v");
            }
            _ => {
                let newk = self.pick(&["k + 1", "3", "NULL", "0"]);
                let newa = self.pick(&["a", "1", "2", "3", "NULL", "a + 1"]);
                self.text(&format!("UPDATE s SET k = {newk}, a = {newa} WHERE "));
                self.tree(&["a".to_owned(), "k".to_owned(), "s.k".to_owned(), "s.a".to_owned()], 0);
                self.text(" RETURNING tableoid::regclass::text, a, k, x");
            }
        }
    }

    /// The statement with its values as constants, or bound as parameters.
    fn render(&self, bind: bool) -> Stmt {
        let (mut sql, mut params) = (String::new(), Vec::new());
        for p in &self.parts {
            match p {
                Part::Text(t) => sql.push_str(t),
                Part::Value(v, true) if bind => {
                    params.push((*v != "NULL").then(|| (*v).to_owned()));
                    sql.push_str(&format!("${}", params.len()));
                }
                Part::Value(v, _) => sql.push_str(v),
            }
        }
        Stmt { sql, params }
    }
}

fn generated_statements() -> Vec<Stmt> {
    let mut rng = Rng(0x5EED_0420_0000_0003);
    let mut out = Vec::new();
    for _ in 0..GENERATED {
        let mut t = Template { rng: Rng(rng.next() | 1), parts: Vec::new() };
        t.statement();
        out.push(t.render(false));
        let bound = t.render(true);
        if !bound.params.is_empty() {
            out.push(bound);
        }
    }
    out
}

#[test]
fn partition_locks_match_postgres_on_generated_joins() {
    differential(&JOINS, &generated_statements());
}

/// Tables keyed by the types whose constants are equal as the type but not as text:
/// `char(2)`, numeric, date, timestamp, float8, int, a domain over int, bool and text.
const TYPED_KEYS: &str = "CREATE DOMAIN dint AS int; \
    CREATE TABLE c (k char(2), v int) PARTITION BY LIST (k); CREATE TABLE c1 PARTITION OF c FOR VALUES IN ('a'); \
    CREATE TABLE c2 PARTITION OF c FOR VALUES IN ('b'); CREATE TABLE cd PARTITION OF c DEFAULT; \
    INSERT INTO c VALUES ('a', 1), ('b', 2), ('a ', 3); \
    CREATE TABLE n (k numeric, v int) PARTITION BY LIST (k); CREATE TABLE n1 PARTITION OF n FOR VALUES IN (1); \
    CREATE TABLE n2 PARTITION OF n FOR VALUES IN (2); CREATE TABLE nd PARTITION OF n DEFAULT; INSERT INTO n VALUES (1, 1), (2, 2); \
    CREATE TABLE d (k date, v int) PARTITION BY LIST (k); CREATE TABLE d1 PARTITION OF d FOR VALUES IN ('2020-01-01'); \
    CREATE TABLE d2 PARTITION OF d FOR VALUES IN ('2021-01-01'); CREATE TABLE dd PARTITION OF d DEFAULT; \
    INSERT INTO d VALUES ('2020-01-01', 1), ('2021-01-01', 2); \
    CREATE TABLE s (k timestamp, v int) PARTITION BY LIST (k); CREATE TABLE s1 PARTITION OF s FOR VALUES IN ('2020-01-01'); \
    CREATE TABLE s2 PARTITION OF s FOR VALUES IN ('2021-01-01'); CREATE TABLE sd PARTITION OF s DEFAULT; \
    INSERT INTO s VALUES ('2020-01-01', 1), ('2021-01-01', 2); \
    CREATE TABLE f (k float8, v int) PARTITION BY LIST (k); CREATE TABLE f1 PARTITION OF f FOR VALUES IN (1); \
    CREATE TABLE f2 PARTITION OF f FOR VALUES IN (2); CREATE TABLE fd PARTITION OF f DEFAULT; INSERT INTO f VALUES (1, 1), (2, 2); \
    CREATE TABLE i (k int, v int) PARTITION BY LIST (k); CREATE TABLE i1 PARTITION OF i FOR VALUES IN (1); \
    CREATE TABLE i2 PARTITION OF i FOR VALUES IN (2); CREATE TABLE id PARTITION OF i DEFAULT; INSERT INTO i VALUES (1, 1), (2, 2); \
    CREATE TABLE m (k dint, v int) PARTITION BY LIST (k); CREATE TABLE m1 PARTITION OF m FOR VALUES IN (1); \
    CREATE TABLE m2 PARTITION OF m FOR VALUES IN (2); CREATE TABLE md PARTITION OF m DEFAULT; INSERT INTO m VALUES (1, 1), (2, 2); \
    CREATE TABLE b (k bool, v int) PARTITION BY LIST (k); CREATE TABLE b1 PARTITION OF b FOR VALUES IN (true); \
    CREATE TABLE b2 PARTITION OF b FOR VALUES IN (false); INSERT INTO b VALUES (true, 1), (false, 2); \
    CREATE TABLE x (k text, v int) PARTITION BY LIST (k); CREATE TABLE x1 PARTITION OF x FOR VALUES IN ('a'); \
    CREATE TABLE x2 PARTITION OF x FOR VALUES IN ('b'); CREATE TABLE xd PARTITION OF x DEFAULT; INSERT INTO x VALUES ('a', 1), ('b', 2)";

/// (table, WHERE clause, values bound to its parameters, rows it matches).
const TYPED_KEY_CLAUSES: &[(&str, &str, &[&str], usize)] = &[
    ("c", "k = 'a ' AND k = 'a'", &[], 2),
    ("c", "NOT (k <> 'a ') AND k IN ('a')", &[], 2),
    ("c", "k = $1 AND k = $2", &["a ", "a"], 2),
    ("c", "k IN ($1) AND k = $2", &["a ", "a"], 2),
    ("c", "k = 'a' AND k = 'b'", &[], 0),
    ("n", "k = '1' AND k = '1.00'", &[], 1),
    ("n", "k = 1 AND k = '1.0'", &[], 1),
    ("n", "k = $1 AND k = $2", &["1", "1.00"], 1),
    ("n", "k = '1' AND k = '2'", &[], 0),
    ("d", "k = '2020-01-01' AND k = '2020-1-1'", &[], 1),
    ("d", "k = '2020-01-01' AND k = 'Jan 1 2020'", &[], 1),
    ("d", "k = $1 AND k = $2", &["2020-01-01", "2020-1-1"], 1),
    ("s", "k = '2020-01-01' AND k = '2020-01-01 00:00'", &[], 1),
    ("f", "k = '1' AND k = '1.0'", &[], 1),
    ("i", "k = '1' AND k = '01'", &[], 1),
    ("i", "k = 1 AND k = '01'", &[], 1),
    ("i", "k = $1 AND k = $2", &["1", "01"], 1),
    ("i", "k = '1' AND k = '2'", &[], 0),
    ("i", "k = 1 AND k = 2", &[], 0),
    ("m", "k = '1' AND k = '01'", &[], 1),
    ("b", "k = 'yes' AND k = 't'", &[], 1),
    ("b", "k = true AND k = 't'", &[], 1),
    ("x", "k = 'a' AND k = 'a'::char(2)", &[], 1),
    ("x", "k = 'a ' AND k = 'a'", &[], 0),
];

/// Two constants of one key are compared as the key's type (blocker 1 of the sixth review of
/// #420): `k = '1' AND k = '01'` on an int key is `k = 1`. A SELECT, a DELETE and an UPDATE
/// find the rows they match, as with `enable_partition_pruning` off, and lock the partitions
/// of those rows.
#[test]
fn two_constants_compare_as_the_key_type() {
    let db = TestDb::new();
    let mut c = db.connect();
    c.batch_execute(TYPED_KEYS).expect("setup");
    let mut failures = Vec::new();
    for &(table, clause, params, want) in TYPED_KEY_CLAUSES {
        let params: Vec<Option<String>> = params.iter().map(|p| Some((*p).to_owned())).collect();
        for sql in [
            format!("SELECT tableoid::regclass::text, v FROM {table} WHERE {clause}"),
            format!("DELETE FROM {table} WHERE {clause} RETURNING tableoid::regclass::text, v"),
            format!("UPDATE {table} SET v = v + 10 WHERE {clause} RETURNING tableoid::regclass::text, v - 10"),
        ] {
            let s = Stmt { sql, params: params.clone() };
            c.batch_execute("BEGIN").expect("BEGIN");
            let rows = run_raw(&mut c, &s);
            let held = locked(&mut c);
            c.batch_execute("ROLLBACK").expect("ROLLBACK");
            let unpruned = unpruned(&mut c, &s);
            match &rows {
                Ok(r) if r.len() == want => {}
                r => failures.push(format!("{}: {r:?}, want {want} rows", s.key())),
            }
            if rows != unpruned {
                failures.push(format!("{}: {rows:?}, with enable_partition_pruning off {unpruned:?}", s.key()));
            }
            for row in rows.unwrap_or_default() {
                let part = String::from_utf8(row[0].clone().unwrap_or_default()).expect("relname");
                if !held.contains(&part) {
                    failures.push(format!("{}: a row of {part}, which it does not lock (locked: {held:?})", s.key()));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

/// Tables with a date or time key: `tz` and `tr` by range over timestamptz and timestamp, split
/// at noon, `tl` by list over timestamptz, `th` and `tg` hashed over the same, `dk`, `dl`, `dh` and `dm` by range, by list, hashed
/// and by range with a second column over date, `ny` by range over timestamp, read in New York's time.
const TIME_KEYS: &str = "SET timezone = 'UTC'; \
    CREATE TABLE tz (k timestamptz, v int) PARTITION BY RANGE (k); \
    CREATE TABLE tz1 PARTITION OF tz FOR VALUES FROM ('2024-01-01') TO ('2024-01-01 12:00'); \
    CREATE TABLE tz2 PARTITION OF tz FOR VALUES FROM ('2024-01-01 12:00') TO ('2024-02-01'); \
    INSERT INTO tz VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2); \
    CREATE TABLE tl (k timestamptz, v int) PARTITION BY LIST (k); \
    CREATE TABLE tl1 PARTITION OF tl FOR VALUES IN ('2024-01-01'); \
    CREATE TABLE tl2 PARTITION OF tl FOR VALUES IN ('2024-01-01 13:00'); \
    INSERT INTO tl VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2); \
    CREATE TABLE tr (k timestamp, v int) PARTITION BY RANGE (k); \
    CREATE TABLE tr1 PARTITION OF tr FOR VALUES FROM ('2024-01-01') TO ('2024-01-01 12:00'); \
    CREATE TABLE tr2 PARTITION OF tr FOR VALUES FROM ('2024-01-01 12:00') TO ('2024-02-01'); \
    INSERT INTO tr VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2); \
    CREATE TABLE th (k timestamptz, v int) PARTITION BY HASH (k); \
    CREATE TABLE th1 PARTITION OF th FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
    CREATE TABLE th2 PARTITION OF th FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
    INSERT INTO th VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2); \
    CREATE TABLE tg (k timestamp, v int) PARTITION BY HASH (k); \
    CREATE TABLE tg1 PARTITION OF tg FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
    CREATE TABLE tg2 PARTITION OF tg FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
    INSERT INTO tg VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2); \
    CREATE TABLE dk (k date, v int) PARTITION BY RANGE (k); \
    CREATE TABLE dk1 PARTITION OF dk FOR VALUES FROM ('2023-12-01') TO ('2024-01-01'); \
    CREATE TABLE dk2 PARTITION OF dk FOR VALUES FROM ('2024-01-01') TO ('2024-02-01'); \
    INSERT INTO dk VALUES ('2023-12-31', 1), ('2024-01-01', 2); \
    CREATE TABLE dl (k date, v int) PARTITION BY LIST (k); \
    CREATE TABLE dl1 PARTITION OF dl FOR VALUES IN ('2023-12-31'); \
    CREATE TABLE dl2 PARTITION OF dl FOR VALUES IN ('2024-01-01'); \
    INSERT INTO dl VALUES ('2023-12-31', 1), ('2024-01-01', 2); \
    CREATE TABLE dh (k date, v int) PARTITION BY HASH (k); \
    CREATE TABLE dh1 PARTITION OF dh FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
    CREATE TABLE dh2 PARTITION OF dh FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
    INSERT INTO dh VALUES ('2023-12-31', 1), ('2024-01-01', 2); \
    CREATE TABLE dm (k date, v int) PARTITION BY RANGE (k, v); \
    CREATE TABLE dm1 PARTITION OF dm FOR VALUES FROM ('2023-12-01', 0) TO ('2024-01-01', 0); \
    CREATE TABLE dm2 PARTITION OF dm FOR VALUES FROM ('2024-01-01', 0) TO ('2024-02-01', 0); \
    INSERT INTO dm VALUES ('2023-12-31', 1), ('2024-01-01', 2); \
    CREATE TABLE tm (k timestamp, v int) PARTITION BY RANGE (k, v); \
    CREATE TABLE tm1 PARTITION OF tm FOR VALUES FROM ('2024-01-01', 0) TO ('2024-02-01', 0); \
    CREATE TABLE tm2 PARTITION OF tm FOR VALUES FROM ('2024-02-01', 0) TO ('2024-03-01', 0); \
    INSERT INTO tm VALUES ('2024-01-01', 1), ('2024-02-01', 2); \
    CREATE TABLE ts (k timestamp, v int) PARTITION BY LIST (k); \
    CREATE TABLE ts1 PARTITION OF ts FOR VALUES IN ('2024-01-01'); \
    CREATE TABLE ts2 PARTITION OF ts FOR VALUES IN ('2024-01-01 13:00'); \
    INSERT INTO ts VALUES ('2024-01-01', 1), ('2024-01-01 13:00', 2); \
    CREATE TABLE ny (k timestamp, v int) PARTITION BY RANGE (k); \
    CREATE TABLE ny1 PARTITION OF ny FOR VALUES FROM ('2024-03-01') TO ('2024-03-10 03:00'); \
    CREATE TABLE ny2 PARTITION OF ny FOR VALUES FROM ('2024-03-10 03:00') TO ('2024-04-01'); \
    INSERT INTO ny VALUES ('2024-03-10 01:00', 1), ('2024-03-10 03:30', 2); \
    CREATE FUNCTION same_i(date) RETURNS date IMMUTABLE LANGUAGE plpgsql AS 'BEGIN RETURN $1; END'; \
    CREATE FUNCTION same_s(date) RETURNS date STABLE LANGUAGE plpgsql AS 'BEGIN RETURN $1; END'";

/// A table of [`TIME_KEYS`], a condition, the types declared for its `$1` when it has one
/// (bound to NULL; empty: inferred), the `v` of the matching rows and the partitions PostgreSQL locks.
type TypedNull = (&'static str, &'static str, Option<&'static [PgType]>, &'static [i32], &'static [&'static str]);

const TYPED_NULLS: &[TypedNull] = &[
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', NULL::date])", None, &[1], &["tz1", "tz2"]),
    ("tz", "k = ANY (ARRAY[NULL::date, '2024-01-01 13:00'])", None, &[1], &["tz1", "tz2"]),
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', NULL::timestamp])", None, &[2], &["tz1", "tz2"]),
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', NULL::timestamptz])", None, &[2], &["tz2"]),
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', NULL::date, NULL::timestamptz])", None, &[2], &["tz2"]),
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', $1::date])", Some(&[]), &[1], &["tz1", "tz2"]),
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', $1::timestamptz])", Some(&[]), &[2], &["tz2"]),
    ("tz", "k IN ('2024-01-01 13:00', NULL::date)", None, &[2], &["tz2"]),
    ("tz", "k = ANY (ARRAY[NULL::date])", None, &[], &["tz1", "tz2"]),
    ("tz", "k >= ALL (ARRAY['2024-01-01 13:00', NULL::date])", None, &[], &["tz1", "tz2"]),
    ("th", "k = ANY (ARRAY['2024-01-01 13:00', NULL::date])", None, &[1], &["th1", "th2"]),
    ("dk", "k < ANY (ARRAY['2024-01-01 13:00', NULL::timestamp])", None, &[1, 2], &["dk1", "dk2"]),
    ("dk", "k < ANY (ARRAY['2024-01-01 13:00', $1::timestamp])", Some(&[]), &[1, 2], &["dk1", "dk2"]),
    ("dk", "k < ANY (ARRAY['2024-01-01 13:00', NULL::timestamptz])", None, &[1, 2], &["dk1", "dk2"]),
    ("dk", "k < ANY (ARRAY['2024-01-01', NULL::date])", None, &[1], &["dk1"]),
    ("dk", "k = ANY (ARRAY[date '2024-01-01', NULL::timestamptz])", None, &[2], &["dk1", "dk2"]),
    ("tr", "k = ANY (ARRAY['2024-01-01 13:00', NULL::date])", None, &[1], &["tr1"]),
    ("tr", "k = ANY (ARRAY['2024-01-01 13:00', NULL::timestamptz])", None, &[2], &["tr1", "tr2"]),
    ("tr", "k = ANY (ARRAY[date '2024-01-01', NULL::timestamptz])", None, &[1], &["tr1", "tr2"]),
    // A list takes the type it shares with the key: the literals below are midnight of
    // 2024-01-01 as timestamptz, and another time or day as the key's type.
    ("tr", "k IN ('2024-01-01 13:00+13', NULL::timestamptz)", None, &[1], &["tr1", "tr2"]),
    ("tr", "k IN (NULL::timestamptz, '2024-01-01 13:00+13')", None, &[1], &["tr1", "tr2"]),
    ("tr", "k IN ('2024-01-01 13:00+13', NULL::timestamptz + NULL)", None, &[1], &["tr1", "tr2"]),
    ("tr", "k IN ('2024-01-01 13:00+13', $1::timestamptz)", Some(&[]), &[1], &["tr1", "tr2"]),
    ("tr", "k IN ('2024-01-01 13:00+13', $1)", Some(&[PgType::TIMESTAMPTZ]), &[1], &["tr1", "tr2"]),
    ("tr", "k NOT IN ('2024-01-01 13:00+13', NULL::timestamptz)", None, &[], &["tr1", "tr2"]),
    ("tr", "k IN ('2024-01-01 13:00+13', NULL::date)", None, &[2], &["tr2"]),
    ("tr", "k IN ('2024-01-01 13:00+13', $1)", Some(&[]), &[2], &["tr2"]),
    ("tr", "k IN ('2024-01-01 13:00+13', NULL)", None, &[2], &["tr2"]),
    ("tg", "k IN ('2024-01-01 13:00+13', NULL::timestamptz)", None, &[1], &["tg1", "tg2"]),
    ("tg", "k IN ('2024-01-01 13:00+13', $1)", Some(&[PgType::TIMESTAMPTZ]), &[1], &["tg1", "tg2"]),
    ("dk", "k IN ('2023-12-31 19:00-05', NULL::timestamptz)", None, &[2], &["dk1", "dk2"]),
    ("dk", "k IN ('2023-12-31 19:00-05', $1::timestamptz)", Some(&[]), &[2], &["dk1", "dk2"]),
    ("dk", "k IN ('2023-12-31 19:00-05', $1)", Some(&[PgType::TIMESTAMPTZ]), &[2], &["dk1", "dk2"]),
    ("dk", "k IN ('2023-12-31 19:00-05', NULL::date)", None, &[1], &["dk1"]),
    ("dk", "k IN ('2023-12-31 19:00-05', $1)", Some(&[]), &[1], &["dk1"]),
    // A declared type, without a cast, gives an array its type too.
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', $1])", Some(&[PgType::DATE]), &[1], &["tz1", "tz2"]),
    ("tr", "k = ANY (ARRAY['2024-01-01 13:00', $1])", Some(&[PgType::DATE]), &[1], &["tr1"]),
    ("dk", "k < ANY (ARRAY['2024-01-01 13:00', $1])", Some(&[PgType::TIMESTAMP]), &[1, 2], &["dk1", "dk2"]),
    // Beside a timestamp a date key is compared as its midnight, and still pruned.
    ("dk", "k IN ('2023-12-31', $1)", Some(&[PgType::TIMESTAMP]), &[1], &["dk1"]),
    ("dk", "k = ANY (ARRAY['2023-12-31', $1])", Some(&[PgType::TIMESTAMP]), &[1], &["dk1"]),
    ("dk", "k IN ('2023-12-31 19:00-05', $1)", Some(&[PgType::TIMESTAMP]), &[], &["dk1"]),
    ("dk", "k IN ('2023-12-31 19:00-05', NULL::timestamp)", None, &[], &["dk1"]),
    ("dk", "k NOT IN ('2023-12-31', NULL::timestamp)", None, &[], &["dk1", "dk2"]),
    ("dk", "k = ANY (ARRAY[date '2023-12-31', timestamp '2023-12-31 19:00'])", None, &[1], &["dk1"]),
    ("dk", "k < ANY (ARRAY['2024-01-01', NULL::timestamp])", None, &[1], &["dk1"]),
    ("dk", "k <= ANY (ARRAY['2023-12-31 19:00', NULL::timestamp])", None, &[1], &["dk1"]),
    ("dk", "k > ANY (ARRAY['2023-12-31 19:00', NULL::timestamp])", None, &[2], &["dk1", "dk2"]),
    ("dk", "k >= ANY (ARRAY['2023-12-31 19:00', NULL::timestamp])", None, &[2], &["dk1", "dk2"]),
    ("dk", "k < ANY (ARRAY['infinity', NULL::timestamp])", None, &[1, 2], &["dk1", "dk2"]),
    ("dl", "k IN ('2023-12-31', $1)", Some(&[PgType::TIMESTAMP]), &[1], &["dl1"]),
    ("dl", "k IN ('2023-12-31 19:00', NULL::timestamp)", None, &[], &[]),
    ("dl", "k <> ALL (ARRAY['2023-12-31', timestamp '2023-12-31 19:00'])", None, &[2], &["dl2"]),
    ("dm", "k IN ('2023-12-31 19:00', $1)", Some(&[PgType::TIMESTAMP]), &[], &["dm1"]),
    ("dm", "k > ANY (ARRAY['2023-12-31 19:00', NULL::timestamp])", None, &[2], &["dm1", "dm2"]),
    // An array with a cast that depends on settings is no constant: none of its elements prunes.
    ("dm", "k >= ALL (ARRAY['2024-01-01', '2024-01-01'::text::timestamp])", None, &[2], &["dm1", "dm2"]),
    ("dl", "k >= ALL (ARRAY[NULL, '2024-01-01'::text::timestamp])", None, &[], &["dl1", "dl2"]),
    ("dl", "k NOT IN (NULL, '2024-01-01'::text::timestamp)", None, &[], &["dl1", "dl2"]),
    ("tz", "k < ALL (ARRAY[NULL, timestamp '2024-01-01', NULL::timestamptz])", None, &[], &["tz1", "tz2"]),
    ("tl", "k NOT IN (NULL, timestamp '2024-01-01')", None, &[], &["tl1", "tl2"]),
    // Nor with a function that is not immutable, or a column.
    ("tm", "k < ALL (ARRAY[timestamp '2024-01-15', localtimestamp])", None, &[1], &["tm1", "tm2"]),
    ("tm", "k < ALL (ARRAY[timestamp '2024-01-15', k + interval '1 day'])", None, &[1], &["tm1", "tm2"]),
    ("tr", "k < ALL (ARRAY[NULL::timestamp, localtimestamp])", None, &[], &["tr1", "tr2"]),
    ("tr", "k < ALL (ARRAY[NULL::timestamp, k])", None, &[], &["tr1", "tr2"]),
    ("ts", "k NOT IN (NULL::timestamp, localtimestamp)", None, &[], &["ts1", "ts2"]),
    ("ts", "k NOT IN (timestamp '2024-01-01', localtimestamp)", None, &[2], &["ts1", "ts2"]),
    ("dm", "k < ALL (ARRAY[date '2024-01-01', current_date])", None, &[1], &["dm1", "dm2"]),
    ("dm", "k < ALL (ARRAY[date '2024-01-01', same_s('2024-01-15')])", None, &[1], &["dm1", "dm2"]),
    ("dm", "k < ALL (ARRAY[date '2024-01-01', same_i(current_date)])", None, &[1], &["dm1", "dm2"]),
    // The planner folds an immutable one of constants, also a user's.
    ("dm", "k < ALL (ARRAY[date '2024-01-01', date '2024-01-14' + 1])", None, &[1], &["dm1"]),
    ("dm", "k < ALL (ARRAY[date '2024-01-01', same_i('2024-01-15')])", None, &[1], &["dm1"]),
    ("ts", "k NOT IN (timestamp '2024-01-01', timestamp '2024-01-01' + interval '13 hours')", None, &[], &[]),
    // An element of a list with a column is compared by itself: the other one still prunes.
    ("ts", "k NOT IN (NULL::timestamp, k + interval '1 day')", None, &[], &[]),
    // A NULL of an expression has a type too: that of timestamptz arithmetic makes the array one.
    ("tr", "k = ANY (ARRAY[timestamp '2024-01-01', NULL::timestamptz + interval '1 day'])", None, &[1], &["tr1", "tr2"]),
    ("tr", "k = ANY (ARRAY[date '2024-01-01', NULL::timestamptz + interval '1 day'])", None, &[1], &["tr1", "tr2"]),
    ("tr", "k = ANY (ARRAY[timestamp '2024-01-01', $1 + interval '1 day'])", Some(&[PgType::TIMESTAMPTZ]), &[1], &["tr1", "tr2"]),
    ("tr", "k = ANY (ARRAY[timestamp '2024-01-01', NULL::timestamp + interval '1 day'])", None, &[1], &["tr1"]),
    ("dk", "k = ANY (ARRAY[timestamp '2024-01-01', NULL::timestamptz + interval '1 day'])", None, &[2], &["dk1", "dk2"]),
    ("dk", "k = ANY (ARRAY[date '2024-01-01', NULL::timestamptz + interval '1 day'])", None, &[2], &["dk1", "dk2"]),
    ("dk", "k = ANY (ARRAY[date '2024-01-01', NULL::date + 1])", None, &[2], &["dk2"]),
    ("tm", "k = ANY (ARRAY[timestamp '2024-01-01', NULL::timestamptz + interval '1 day'])", None, &[1], &["tm1", "tm2"]),
    ("tz", "k = ANY (ARRAY['2024-01-01 13:00', NULL::timestamptz + interval '1 day'])", None, &[2], &["tz2"]),
    // 02:30 is in the gap of a daylight saving change, and 03:30 as a timestamptz.
    ("ny", "k = ANY (ARRAY[timestamp '2024-03-10 02:30', NULL::timestamptz + interval '1 day'])", None, &[2], &["ny1", "ny2"]),
    ("tz", "k >= ALL (ARRAY['2024-01-01', date_trunc('day', NULL::timestamptz)])", None, &[], &[]),
    ("tz", "k >= ALL (ARRAY['2024-01-01', date_trunc('day', timestamptz '2024-01-01')])", None, &[1, 2], &["tz1", "tz2"]),
    ("tl", "k NOT IN (NULL, coalesce(NULL::timestamptz, NULL))", None, &[], &[]),
    // The planner evaluates no argument of `coalesce` after a constant that is not NULL.
    ("tz", "k = coalesce(timestamptz '2024-01-01', to_timestamp(1/0))", None, &[1], &["tz1"]),
    ("tz", "k = coalesce(NULL::timestamptz, timestamptz '2024-01-01', to_timestamp(1/0))", None, &[1], &["tz1"]),
    ("tz", "k = date_trunc('day', coalesce(timestamptz '2024-01-01', to_timestamp(1/0)))", None, &[1], &["tz1", "tz2"]),
    ("tr", "k = ANY (ARRAY[timestamp '2024-01-01', date_trunc('day', NULL::timestamptz)])", None, &[1], &["tr1", "tr2"]),
    // The type of a whole array decides as well, also when it is NULL or has only NULLs.
    ("tr", "k = ANY (NULL::timestamptz[])", None, &[], &["tr1", "tr2"]),
    ("tr", "k < ALL ('{NULL}'::timestamptz[])", None, &[], &["tr1", "tr2"]),
    ("tr", "k = ANY ($1::timestamptz[])", Some(&[]), &[], &["tr1", "tr2"]),
    ("tr", "k = ANY ($1)", Some(&[PgType::TIMESTAMPTZ_ARRAY]), &[], &["tr1", "tr2"]),
    ("tr", "k = ANY (NULL::timestamp[])", None, &[], &[]),
    ("tr", "k = ANY ($1)", Some(&[PgType::TIMESTAMP_ARRAY]), &[], &[]),
    ("tr", "k = ANY ($1)", Some(&[PgType::DATE_ARRAY]), &[], &[]),
    ("tr", "k < ALL ('{NULL}'::date[])", None, &[], &[]),
    ("tm", "k = ANY (NULL::timestamptz[])", None, &[], &["tm1", "tm2"]),
    ("tm", "k < ALL ('{NULL}'::timestamptz[])", None, &[], &["tm1", "tm2"]),
    ("tm", "k = ANY (NULL::timestamp[])", None, &[], &[]),
    ("ts", "k = ANY (NULL::timestamptz[])", None, &[], &["ts1", "ts2"]),
    ("tg", "k = ANY (NULL::timestamptz[])", None, &[], &["tg1", "tg2"]),
    ("tg", "k = ANY (NULL::timestamp[])", None, &[], &[]),
    ("tg", "k = ANY (NULL::date[])", None, &[], &["tg1", "tg2"]),
    ("dk", "k = ANY (NULL::timestamptz[])", None, &[], &["dk1", "dk2"]),
    ("dk", "k = ANY ($1)", Some(&[PgType::TIMESTAMPTZ_ARRAY]), &[], &["dk1", "dk2"]),
    ("dk", "k = ANY (NULL::timestamp[])", None, &[], &[]),
    ("dk", "k = ANY (NULL::date[])", None, &[], &[]),
    ("dh", "k = ANY (NULL::timestamp[])", None, &[], &["dh1", "dh2"]),
    ("dh", "k = ANY (NULL::date[])", None, &[], &[]),
    ("tz", "k = ANY (NULL::date[])", None, &[], &["tz1", "tz2"]),
    ("tz", "k < ALL ('{NULL}'::timestamp[])", None, &[], &["tz1", "tz2"]),
    ("tz", "k = ANY ($1)", Some(&[PgType::DATE_ARRAY]), &[], &["tz1", "tz2"]),
    ("tz", "k = ANY (NULL::timestamptz[])", None, &[], &[]),
    ("th", "k = ANY (NULL::date[])", None, &[], &["th1", "th2"]),
    ("tl", "k = ANY (NULL::timestamp[])", None, &[], &["tl1", "tl2"]),
    // An array's cast that depends on settings is no constant, also of a NULL array.
    ("dk", "k = ANY (NULL::timestamptz[]::date[])", None, &[], &["dk1", "dk2"]),
    ("dk", "k = ANY (NULL::text[]::date[])", None, &[], &["dk1", "dk2"]),
    ("dk", "k = ANY (NULL::timestamp[]::date[])", None, &[], &[]),
    ("dk", "k = ANY (ARRAY[NULL::timestamptz]::date[])", None, &[], &["dk1", "dk2"]),
    ("tr", "k < ALL ('{NULL}'::timestamptz[]::timestamp[])", None, &[], &["tr1", "tr2"]),
    ("tm", "k = ANY (NULL::timestamptz[]::timestamp[])", None, &[], &["tm1", "tm2"]),
    ("tl", "k = ANY (NULL::date[]::timestamptz[])", None, &[], &["tl1", "tl2"]),
    // `<>` prunes a list level only, by a NULL array too.
    ("tr", "k <> ALL (NULL::timestamp[])", None, &[], &["tr1", "tr2"]),
    ("tm", "k <> ALL (NULL::timestamp[])", None, &[], &["tm1", "tm2"]),
    ("tg", "k < ALL (NULL::timestamp[])", None, &[], &["tg1", "tg2"]),
    ("ts", "k <> ALL (NULL::timestamp[])", None, &[], &[]),
    // That `=` is in no hash operator family.
    ("dh", "k IN ('2023-12-31', $1)", Some(&[PgType::TIMESTAMP]), &[1], &["dh1", "dh2"]),
    ("dh", "k = ANY (ARRAY['2023-12-31', NULL::timestamp])", None, &[1], &["dh1", "dh2"]),
];

/// A NULL with a type gives a list or an array its type like any other element: the untyped literals beside
/// it are read as that type, and the comparison is that type's.
#[test]
fn a_typed_null_types_the_list_or_array_a_key_is_compared_with() {
    let db = TestDb::new();
    let mut c = db.connect();
    c.batch_execute(TIME_KEYS).expect("setup");
    let mut failures = Vec::new();
    for &(table, clause, types, want, parts) in TYPED_NULLS {
        for sql in [
            format!("SELECT v FROM {table} WHERE {clause}"),
            format!("UPDATE {table} SET v = v WHERE {clause} RETURNING v"),
            format!("DELETE FROM {table} WHERE {clause} RETURNING v"),
        ] {
            c.batch_execute("BEGIN").expect("BEGIN");
            if table == "ny" {
                c.batch_execute("SET LOCAL timezone = 'America/New_York'").expect("SET");
            }
            let stmt = c.prepare_typed(&sql, types.unwrap_or_default()).expect(&sql);
            let null = TextParam(None);
            let params: &[&(dyn ToSql + Sync)] = if types.is_some() { &[&null] } else { &[] };
            let rows = c.query(&stmt, params).map_err(|e| sqlstate(&e));
            let rows = rows.map(|rows| {
                let mut v: Vec<i32> = rows.iter().map(|r| r.get(0)).collect();
                v.sort_unstable();
                v
            });
            let mut held: Vec<String> = locked(&mut c).into_iter().filter(|l| l.len() == 3 && l.starts_with(table)).collect();
            c.batch_execute("ROLLBACK").expect("ROLLBACK");
            held.sort();
            held.dedup();
            if rows.as_deref() != Ok(want) || held != parts {
                failures.push(format!("{sql} {types:?}: {rows:?} locking {held:?}, want {want:?} locking {parts:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

/// The planner evaluates the arguments of `coalesce` up to its first constant that is not NULL: an error of
/// one after a NULL or after an argument that is no constant fails the statement.
#[test]
fn an_error_in_a_coalesce_argument_that_is_reached_fails_the_statement() {
    let db = TestDb::new();
    let mut c = db.connect();
    c.batch_execute(TIME_KEYS).expect("setup");
    for clause in [
        "k = coalesce(NULL::timestamptz, to_timestamp(1/0))",
        "k = coalesce(now(), to_timestamp(1/0))",
        "k = coalesce(timestamp '2024-01-01', to_timestamp(1/0))",
        "k = coalesce(date_trunc('day', timestamptz '2024-01-01'), to_timestamp(1/0))",
        "k = date_trunc('day', coalesce(NULL::timestamptz, to_timestamp(1/0)))",
    ] {
        for sql in [format!("SELECT v FROM tz WHERE {clause}"), format!("DELETE FROM tz WHERE {clause} RETURNING v")] {
            let e = c.query(&sql, &[]).expect_err(&sql);
            assert_eq!(sqlstate(&e), "22012", "{sql}");
        }
    }
}
