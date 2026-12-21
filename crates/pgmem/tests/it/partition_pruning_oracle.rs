//! Partition pruning must never leave out a partition with a matching row (#414). Generated
//! WHERE clauses (fixed seed, bounded size) over partitioned tables of every shape pruning
//! handles: in one transaction a SELECT (which reads every partition: pgmem prunes only the
//! locks of a query), a DELETE ... RETURNING and an UPDATE ... RETURNING (which run only on
//! the partitions pruning keeps) must return the same rows, or fail with the same SQLSTATE,
//! and every partition holding a returned row must be locked. Each clause runs with its
//! values as constants and, for integer keys, also as bound parameters.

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
    },
    Table {
        name: "ig",
        setup: "CREATE TABLE ig (k int, v int) PARTITION BY RANGE (k); \
                CREATE TABLE ig1 PARTITION OF ig FOR VALUES FROM (0) TO (10); \
                CREATE TABLE ig2 PARTITION OF ig FOR VALUES FROM (20) TO (30); \
                INSERT INTO ig SELECT k, k FROM generate_series(0, 9, 2) k; INSERT INTO ig SELECT k, k FROM generate_series(20, 29, 3) k",
        keys: &[("k", Kind::Int)],
        overflow: true,
    },
    Table {
        name: "il",
        setup: "CREATE TABLE il (k int, v int) PARTITION BY LIST (k); \
                CREATE TABLE il1 PARTITION OF il FOR VALUES IN (1, 2); CREATE TABLE il2 PARTITION OF il FOR VALUES IN (3); \
                CREATE TABLE iln PARTITION OF il FOR VALUES IN (NULL); CREATE TABLE ild PARTITION OF il DEFAULT; \
                INSERT INTO il SELECT k, k FROM generate_series(-2, 8) k; INSERT INTO il VALUES (NULL, 100)",
        keys: &[("k", Kind::Int)],
        overflow: true,
    },
    Table {
        name: "tl",
        setup: "CREATE TABLE tl (k text, v int) PARTITION BY LIST (k); \
                CREATE TABLE tl1 PARTITION OF tl FOR VALUES IN ('a', 'b'); CREATE TABLE tl2 PARTITION OF tl FOR VALUES IN ('c'); \
                CREATE TABLE tld PARTITION OF tl DEFAULT; \
                INSERT INTO tl VALUES ('a', 1), ('b', 2), ('c', 3), ('d', 4), ('e', 5), (NULL, 6)",
        keys: &[("k", Kind::Text)],
        overflow: false,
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
    },
    Table {
        name: "mr",
        setup: "CREATE TABLE mr (a int, k int, v int) PARTITION BY RANGE (a, k); \
                CREATE TABLE mr1 PARTITION OF mr FOR VALUES FROM (MINVALUE, MINVALUE) TO (5, 0); \
                CREATE TABLE mr2 PARTITION OF mr FOR VALUES FROM (5, 0) TO (MAXVALUE, MAXVALUE); \
                INSERT INTO mr SELECT a, k, a * 100 + k FROM generate_series(0, 9, 3) a, generate_series(-4, 4, 4) k",
        keys: &[("a", Kind::Int), ("k", Kind::Int)],
        overflow: false,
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
    },
];

/// One generated clause: its text and, with parameters, their values.
struct Gen<'r> {
    rng: &'r mut Rng,
    table: &'static Table,
    params: Option<Vec<Option<i32>>>,
}

impl Gen<'_> {
    fn int(&mut self) -> Option<i32> {
        if self.rng.chance(8) { None } else { Some(i32::try_from(self.rng.below(70)).expect("small") - 15) }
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
        let (col, kind) = self.table.keys[self.rng.below(self.table.keys.len())];
        let col = if self.rng.chance(30) { format!("{}.{col}", self.table.name) } else { col.to_owned() };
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
                format!("v > {v}")
            }
            7 if kind == Kind::Int => {
                let (a, b) = (self.rng.below(12), self.rng.below(5));
                let big = if self.table.overflow && self.rng.chance(10) { "2147483647 + " } else { "" };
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
            return self.atom();
        }
        match self.rng.below(5) {
            0 | 1 => format!("({} AND {})", self.clause(depth - 1), self.clause(depth - 1)),
            2 | 3 => format!("({} OR {})", self.clause(depth - 1), self.clause(depth - 1)),
            _ => format!("NOT ({})", self.clause(depth - 1)),
        }
    }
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

fn check(c: &mut Client, table: &Table, clause: &str, params: &[Option<i32>]) -> Result<(), String> {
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
                let mut g = Gen { rng: &mut rng, table, params: with_params.then(Vec::new) };
                let clause = g.clause(3);
                let params = g.params.take().unwrap_or_default();
                if let Err(e) = check(&mut c, table, &clause, &params) {
                    failures.push(format!("{}: WHERE {clause} with {params:?}: {e}", table.name));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}
