//! Key lookups give the scan's answer (#421): every generated query runs with lookups and with
//! every table scanned, and the rows (in order), errors and row locks must be the same. The
//! rows read from storage are counted, so a lookup by key is shown not to grow with the table.

use crate::session::{ServerClock, Session};
use pgmem_storage::Database;
use pgmem_types::{Type, Value};
use std::cell::Cell;
use std::sync::Arc;

thread_local! {
    static OFF: Cell<bool> = const { Cell::new(false) };
    static READ: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn disabled() -> bool {
    OFF.with(Cell::get)
}

pub(crate) fn count(n: usize) {
    READ.with(|r| r.set(r.get() + n));
}

fn session(db: &Arc<Database>) -> Session {
    Session::new(Arc::clone(db), Arc::new(ServerClock::default()), "postgres", "postgres", 1)
}

type Outcome = Result<Vec<String>, String>;

fn exec(s: &mut Session, sql: &str, params: &[(Type, Value)]) -> Outcome {
    let (types, values): (Vec<Type>, Vec<Value>) = params.iter().cloned().unzip();
    let mut out = Vec::new();
    for stmt in pgmem_parse::parse(sql).map_err(|e| format!("parse {sql}: {}", e.message))? {
        let r = s.execute(&stmt, &types, &values).map_err(|e| format!("{} {}", e.code, e.message))?;
        out.extend(r.rows.iter().map(|row| format!("{row:?}")));
    }
    Ok(out)
}

fn ok(s: &mut Session, sql: &str) {
    if let Err(e) = exec(s, sql, &[]) {
        panic!("{sql}: {e}");
    }
}

/// The outcome of `sql` with lookups (`off` false) or with every table scanned, and the rows
/// read from storage.
fn measured(s: &mut Session, sql: &str, params: &[(Type, Value)], off: bool) -> (Outcome, usize) {
    OFF.with(|o| o.set(off));
    READ.with(|r| r.set(0));
    let out = exec(s, sql, params);
    OFF.with(|o| o.set(false));
    (out, READ.with(Cell::get))
}

/// A small deterministic generator (xorshift).
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n).unwrap_or(1)).unwrap_or(0)
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

const SCHEMA: &str = "
    CREATE TABLE t (id int4 PRIMARY KEY, k int4, n int8, v text, u uuid, d date, ts timestamp, tz timestamptz, b bytea, f bool, m numeric, q numeric(8,2));
    CREATE INDEX ON t (k);
    CREATE INDEX ON t (n);
    CREATE INDEX ON t (u);
    CREATE INDEX ON t (d);
    CREATE INDEX ON t (ts);
    CREATE INDEX ON t (tz);
    CREATE INDEX ON t (b);
    CREATE INDEX ON t (f);
    CREATE INDEX ON t (m);
    CREATE INDEX ON t (q);
    CREATE UNIQUE INDEX ON t (v);
    INSERT INTO t SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE i % 5 END, i * 3, 'v' || i,
        ('00000000-0000-0000-0000-' || lpad(i::text, 12, '0'))::uuid, date '2026-01-01' + i % 4,
        timestamp '2026-01-01 00:00' + (i % 3) * interval '1 hour', timestamptz '2026-01-01 00:00+00' + (i % 3) * interval '1 hour',
        ('\\x0' || (i % 4))::bytea, i % 2 = 0,
        CASE i % 6 WHEN 0 THEN NULL WHEN 1 THEN 1.0 WHEN 2 THEN 1.00 WHEN 3 THEN 'NaN' WHEN 4 THEN 100 ELSE i END, i * 0.5
        FROM generate_series(1, 40) i;
    DELETE FROM t WHERE id = 13;
    UPDATE t SET k = 4 WHERE id = 20;
    CREATE TABLE c (a int4, b text, w int4, PRIMARY KEY (a, b));
    INSERT INTO c SELECT i % 6, 'b' || (i % 4), i FROM generate_series(1, 30) i ON CONFLICT DO NOTHING;
    CREATE TABLE coll (id text COLLATE \"C\" PRIMARY KEY, x varchar(10) UNIQUE, y int4);
    INSERT INTO coll SELECT 'k' || i, 'x' || i, i FROM generate_series(1, 20) i;
    CREATE COLLATION nocase (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
    CREATE TABLE ling (a text COLLATE \"en_US\", b varchar COLLATE unicode, c text COLLATE nocase);
    CREATE INDEX ON ling (a);
    CREATE INDEX ON ling (b);
    CREATE INDEX ON ling (c);
    INSERT INTO ling SELECT v, v, v FROM (SELECT CASE i % 3 WHEN 0 THEN 'k' WHEN 1 THEN 'K' ELSE 'k ' END || i % 4 FROM generate_series(1, 20) i) x(v);
    INSERT INTO ling VALUES (NULL, NULL, NULL);
    CREATE TABLE o (id int4 PRIMARY KEY, ref int4, big int8, name text);
    INSERT INTO o SELECT i, CASE WHEN i % 4 = 0 THEN NULL ELSE (i * 7) % 45 END, (i * 7) % 45, 'v' || ((i * 3) % 45) FROM generate_series(1, 25) i;
    CREATE TABLE p (id int4, part int4, w text, PRIMARY KEY (id, part)) PARTITION BY LIST (part);
    CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
    CREATE TABLE p2 (w text, junk int4, part int4 NOT NULL, id int4 NOT NULL);
    ALTER TABLE p2 DROP COLUMN junk;
    ALTER TABLE p ATTACH PARTITION p2 FOR VALUES IN (2);
    CREATE TABLE p3 PARTITION OF p DEFAULT;
    INSERT INTO p SELECT i, i % 4, 'w' || i FROM generate_series(1, 30) i;
    CREATE INDEX ON p (id);
    CREATE TABLE h (id int4 PRIMARY KEY, w text);
    CREATE TABLE hc (extra int4) INHERITS (h);
    INSERT INTO h SELECT i, 'h' || i FROM generate_series(1, 10) i;
    INSERT INTO hc SELECT i, 'c' || i, i FROM generate_series(5, 15) i;
    CREATE TABLE m (id int4 PRIMARY KEY);
    INSERT INTO m SELECT generate_series(1, 10);
    ALTER TABLE m ADD COLUMN q int4 DEFAULT 7;
    CREATE INDEX ON m (q);
    INSERT INTO m VALUES (11, 8), (12, 7), (13, NULL);
    ALTER TABLE m ADD COLUMN r numeric DEFAULT 2.50;
    CREATE INDEX ON m (r);
    INSERT INTO m VALUES (14, 7, 2.5), (15, 7, 3);
";

fn database() -> (Arc<Database>, Session) {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(&mut s, SCHEMA);
    (db, s)
}

/// Conditions on one table (`x` is its alias), each with the columns it reads.
const CONDS: &[&str] = &[
    "x.id = {i}",
    "{i} = x.id",
    "x.id = {i}::int8",
    "x.id = 2147483648",
    "x.id = NULL",
    "x.id IN ({i}, {j}, {i})",
    "x.id IN ({i}, NULL)",
    "x.id = ANY ('{{{i},{j}}}')",
    "x.id = ANY ('{{{i},NULL}}')",
    "x.id = ANY (NULL::int[])",
    "x.id = ANY ('{{}}')",
    "x.k = {s}",
    "x.k IN ({s}, {t})",
    "x.n = {i}",
    "x.n = {i}::int2",
    "x.v = 'v{i}'",
    "x.v = 'v{i}'::varchar",
    "x.v = 'V{i}'",
    "x.u = '00000000-0000-0000-0000-{i:012}'",
    "x.d = date '2026-01-0{s}'",
    "x.ts = timestamp '2026-01-01 0{s}:00'",
    "x.tz = timestamptz '2026-01-01 0{s}:00+00'",
    "x.b = '\\x0{s}'::bytea",
    "x.f = true",
    "x.m = 1",
    "x.m = {s}.000",
    "x.m = 1e2",
    "x.m = 'NaN'",
    "x.m IN (1.0, {i}, NULL)",
    "x.m = ANY ('{{1.000,NaN,{i}}}')",
    "x.m = {s}::float8",
    "x.q = {s}.5",
    "x.q = {i}::int8",
    "x.q = 1.501",
    "x.k = {s} AND x.id > {i}",
    "x.id > {i} AND x.k = {s}",
    "x.k = {s} AND 10 / (x.id - {i}) > 0",
    "10 / (x.id - {i}) > 0 AND x.k = {s}",
    "x.id = {i} AND 10 / (x.id - {j}) > 0",
    "x.k = {s} AND x.v = 'v{i}'",
    "x.id = {i} OR x.k = {s}",
    "x.id + 0 = {i}",
    "x.id = {i} AND x.id = {j}",
];

/// Fills `{i}`, `{j}` (ids, some missing) and `{s}`, `{t}` (small values) from `g`.
fn fill(text: &str, g: &mut Gen) -> String {
    let i = g.below(46);
    let j = g.below(46);
    text.replace("{i:012}", &format!("{i:012}"))
        .replace("{i}", &i.to_string())
        .replace("{j}", &j.to_string())
        .replace("{s}", &g.below(6).to_string())
        .replace("{t}", &g.below(6).to_string())
        .replace("{{", "{")
        .replace("}}", "}")
}

/// Queries over the schema; `{c}` is a condition from [`CONDS`] on `x`.
const QUERIES: &[&str] = &[
    "SELECT * FROM t x WHERE {c}",
    "SELECT x.id, x.v FROM t x WHERE {c} ORDER BY x.id DESC",
    "SELECT count(*) FROM t x WHERE {c}",
    "SELECT x.id FROM t x WHERE {c} LIMIT 2",
    "SELECT x.id, x.ctid FROM t x WHERE {c} FOR UPDATE",
    "SELECT x.id FROM t x WHERE {c} FOR SHARE",
    "SELECT o.id, x.id, x.v FROM o JOIN t x ON x.id = o.ref WHERE {c}",
    "SELECT o.id, x.id FROM o LEFT JOIN t x ON x.id = o.ref AND {c}",
    "SELECT o.id, x.id FROM o LEFT JOIN t x ON o.ref = x.id WHERE o.id < 9",
    "SELECT o.id, x.id FROM o JOIN t x ON x.n = o.big",
    "SELECT o.id, x.id FROM o JOIN t x ON x.v = o.name AND x.k = 1",
    "SELECT o.id, x.id FROM o RIGHT JOIN t x ON x.id = o.ref WHERE {c}",
    "SELECT o.id, x.id FROM o FULL JOIN t x ON x.id = o.ref",
    "SELECT y.id, x.id FROM t y JOIN t x ON x.id = y.id WHERE y.id = {i}",
    "SELECT y.id, x.id FROM t y JOIN t x ON x.k = y.k WHERE y.id IN ({i}, {j})",
    "SELECT o.id, (SELECT x.v FROM t x WHERE x.id = o.ref) FROM o",
    "SELECT o.id FROM o WHERE EXISTS (SELECT 1 FROM t x WHERE x.k = o.ref)",
    "SELECT o.id, x.id FROM o, LATERAL (SELECT x.id FROM t x WHERE x.id = o.ref) x",
    "WITH w AS (SELECT * FROM t x WHERE {c}) SELECT id FROM w",
    "SELECT * FROM c WHERE a = {s}",
    "SELECT * FROM c WHERE a = {s} AND b = 'b{t}'",
    "SELECT * FROM c WHERE b = 'b{t}'",
    "SELECT * FROM c WHERE a IN ({s}, {t}) AND b = ANY ('{{b1,b2}}')",
    "SELECT * FROM coll WHERE id = 'k{i}'",
    "SELECT * FROM coll WHERE x = 'x{i}'",
    "SELECT * FROM coll WHERE x = 'x{i}'::text",
    "SELECT o.id, coll.y FROM o JOIN coll ON coll.id = 'k' || o.id",
    "SELECT * FROM ling WHERE a = 'k{s}'",
    "SELECT * FROM ling WHERE b IN ('k{s}', 'K{t}')",
    "SELECT * FROM ling WHERE c = 'K{s}'",
    "SELECT * FROM ling WHERE a COLLATE \"C\" = 'k{s}'",
    "SELECT x.a, y.b FROM ling x JOIN ling y ON y.b = x.a COLLATE \"C\"",
    "SELECT o.id, x.id FROM o JOIN t x ON x.m = o.big",
    "SELECT y.id, x.id FROM t y LEFT JOIN t x ON x.q = y.m WHERE y.id < 12",
    "SELECT * FROM m WHERE r = 2.5",
    "SELECT * FROM p WHERE id = {i}",
    "SELECT tableoid::regclass, * FROM p WHERE id IN ({i}, {j}) AND part = {s}",
    "SELECT * FROM p WHERE part = {s} AND id = {i} FOR UPDATE",
    "SELECT * FROM p2 WHERE id = {i}",
    "SELECT o.id, p.* FROM o JOIN p ON p.id = o.ref",
    "SELECT tableoid::regclass, * FROM h WHERE id = {s}",
    "SELECT tableoid::regclass, * FROM h WHERE id = {i}",
    "SELECT * FROM ONLY h WHERE id = {i}",
    "SELECT * FROM hc WHERE id = {i}",
    "SELECT * FROM m WHERE q = 7",
    "SELECT * FROM m WHERE q = {s} OR q IS NULL",
    "SELECT * FROM m WHERE q IN (7, 8)",
    "SELECT * FROM m WHERE q = NULL",
];

fn check(s: &mut Session, sql: &str, params: &[(Type, Value)], looked_up: &mut usize) {
    let (fast, read) = measured(s, sql, params, false);
    let (slow, scanned) = measured(s, sql, params, true);
    assert_eq!(fast, slow, "{sql} {params:?}: lookup and scan differ");
    if read < scanned {
        *looked_up += 1;
    }
}

#[test]
fn lookups_give_the_scans_rows_order_and_errors() {
    let (_db, mut s) = database();
    let mut g = Gen(0x2545_f491_4f6c_dd1d);
    let mut looked_up = 0;
    let mut total = 0;
    for q in QUERIES {
        for _ in 0..12 {
            let c = fill(g.pick(CONDS), &mut g);
            let sql = fill(&q.replace("{c}", &c), &mut g);
            check(&mut s, &sql, &[], &mut looked_up);
            total += 1;
        }
    }
    // The same in a transaction that changed the tables (its own rows, deleted and updated ones).
    ok(
        &mut s,
        "BEGIN; INSERT INTO t (id, k, v) VALUES (100, 3, 'v100'), (101, 3, 'v101'); DELETE FROM t WHERE id = 5; UPDATE t SET k = 1 WHERE id = 6; INSERT INTO p VALUES (100, 2, 'new'); SAVEPOINT a; DELETE FROM p WHERE id = 6",
    );
    for q in QUERIES {
        for _ in 0..4 {
            let c = fill(g.pick(CONDS), &mut g);
            let sql = fill(&q.replace("{c}", &c), &mut g);
            check(&mut s, &sql, &[], &mut looked_up);
            total += 1;
        }
    }
    for sql in [
        "SELECT * FROM t WHERE id = 100",
        "SELECT * FROM t WHERE id IN (5, 6)",
        "SELECT * FROM t WHERE k = 1",
        "SELECT * FROM p WHERE id = 6",
    ] {
        check(&mut s, sql, &[], &mut looked_up);
    }
    ok(&mut s, "ROLLBACK TO a; ROLLBACK");
    // Parameters, as a driver binds them.
    let int4 = |v: i32| (Type::Int4, Value::Int4(v));
    let text = |v: &str| (Type::Text, Value::Text(v.into()));
    let int4s = Type::Array(Box::new(Type::Int4));
    let params: &[(&str, Vec<(Type, Value)>)] = &[
        ("SELECT v FROM t WHERE id = $1", vec![int4(7)]),
        ("SELECT v FROM t WHERE id = $1", vec![(Type::Int8, Value::Int8(7))]),
        ("SELECT v FROM t WHERE id = $1", vec![(Type::Int4, Value::Null)]),
        ("SELECT v FROM t WHERE id = $1::int8", vec![text("8")]),
        ("SELECT v FROM t WHERE id = $1::int4", vec![text("x")]),
        ("SELECT v FROM t WHERE v = $1", vec![text("v9")]),
        ("SELECT v FROM t WHERE id = ANY ($1)", vec![(int4s.clone(), Value::Array(vec![Value::Int4(3), Value::Int4(1), Value::Null]))]),
        ("SELECT v FROM t WHERE id = ANY ($1)", vec![(int4s, Value::Null)]),
        ("SELECT v FROM t WHERE id = ANY ($1::int8[])", vec![text("{4,2}")]),
        ("SELECT * FROM c WHERE a = $1 AND b = $2", vec![int4(1), text("b1")]),
    ];
    for (sql, p) in params {
        check(&mut s, sql, p, &mut looked_up);
        total += 1;
    }
    assert!(looked_up * 2 > total, "only {looked_up} of {total} queries read fewer rows than a scan");
}

/// Rows on which the conditions of [`FAILS`] fail, each key column nullable or not.
const FAILING_SCHEMA: &str = "
    CREATE TABLE e (id int4 PRIMARY KEY, k int4, n numeric NOT NULL, nn numeric, c text COLLATE \"C\" NOT NULL, cn text COLLATE \"en_US\",
        v text NOT NULL, z int4, big int8, s text);
    CREATE INDEX ON e (k);
    CREATE INDEX ON e (n);
    CREATE INDEX ON e (nn);
    CREATE INDEX ON e (c);
    CREATE INDEX ON e (cn);
    CREATE INDEX ON e (v, k);
    INSERT INTO e SELECT i, CASE WHEN i % 5 <> 0 THEN i % 4 END, (i % 6) * 1.50, CASE WHEN i % 4 <> 0 THEN (i % 3) * 1.0 END, 'c' || i % 6,
        CASE WHEN i % 4 <> 0 THEN 'c' || i % 5 END, 'c' || i % 5, CASE WHEN i % 7 <> 0 THEN i % 5 END, i, CASE WHEN i % 3 = 0 THEN 'x' ELSE i::text END
        FROM generate_series(1, 30) i;
    CREATE TABLE pe (LIKE e) PARTITION BY RANGE (id);
    CREATE TABLE pe1 PARTITION OF pe FOR VALUES FROM (0) TO (12);
    CREATE TABLE pe2 PARTITION OF pe DEFAULT;
    ALTER TABLE pe ADD PRIMARY KEY (id);
    CREATE INDEX ON pe (nn);
    CREATE INDEX ON pe (c);
    INSERT INTO pe SELECT * FROM e;
    CREATE TABLE o (id int4 PRIMARY KEY, ref int4, num numeric, name text);
    INSERT INTO o SELECT i, CASE WHEN i % 4 <> 0 THEN i * 5 % 33 END, i % 6 * 1.5, 'c' || i % 6 FROM generate_series(1, 8) i;
";

/// Conditions that pin a key column of `e`.
const KEYS: &[&str] = &[
    "x.id = {i}",
    "x.id IN ({i}, {j})",
    "x.id IN ({i}, NULL)",
    "x.id = ANY ('{{{i},{j}}}')",
    "x.k = {s}",
    "x.k IN ({s}, {t})",
    "x.n = {s} * 1.5",
    "x.n = 3.0",
    "x.n IN (1.5, {s}, NULL)",
    "x.nn = {s}",
    "x.nn = ANY ('{{1.00,{s}}}')",
    "x.c = 'c{s}'",
    "x.c IN ('c{s}', 'c{t}')",
    "x.cn = 'c{s}'",
    "x.v = 'c{s}'",
    "x.v = 'c{s}' AND x.k = {t}",
];

/// Conditions that fail on some rows: division by zero, casts, overflow.
const FAILS: &[&str] = &[
    "10 / (x.id - {i}) > 0",
    "10 / x.z > 0",
    "10 % (x.k - {s}) >= 0",
    "1 / (x.n - 1.5) > 0",
    "x.s::int4 > 0",
    "x.s::numeric <> {s}",
    "(x.id * 1500)::int2 > 0",
    "x.id + 2147483630 > 0",
    "x.big * 500000000000000000 > 0",
    "sqrt(x.z - {s}) >= 0",
];

const SAFE: &[&str] = &["x.z >= {s}", "x.id > {i}", "x.z IS NOT NULL", "x.k <> {s}"];

/// Where a failing condition stands: `{k}` is one of [`KEYS`], `{f}` of [`FAILS`], `{p}` of [`SAFE`].
const SHAPES: &[&str] = &[
    "{k} AND {f}",
    "{f} AND {k}",
    "{k} AND {p} AND {f}",
    "{p} AND {k} AND {f}",
    "{f} AND {k} AND {f}",
    "{k} AND {k} AND {f}",
    "{k} AND {f} AND {k}",
    "{k} AND ({f} OR {p})",
    "({p} OR {f}) AND {k}",
    "NOT ({k} AND {f}) AND {k}",
];

const FAILING_QUERIES: &[&str] = &[
    "SELECT * FROM e x WHERE {c}",
    "SELECT count(*) FROM e x WHERE {c}",
    "SELECT x.id FROM e x WHERE {c} LIMIT 1",
    "SELECT x.id FROM e x WHERE {c} FOR UPDATE",
    "SELECT x.id FROM (SELECT * FROM e x WHERE {f}) x WHERE {k}",
    "SELECT x.id FROM (SELECT * FROM e x WHERE {k}) x WHERE {f}",
    "SELECT tableoid::regclass, * FROM pe x WHERE {c}",
    "SELECT o.id, x.id FROM o JOIN e x ON x.id = o.ref WHERE {c}",
    "SELECT o.id, x.id FROM o JOIN e x ON x.n = o.num AND {f}",
    "SELECT o.id, x.id FROM o LEFT JOIN e x ON x.c = o.name AND {c}",
    "SELECT o.id, (SELECT count(*) FROM e x WHERE x.nn = o.num AND {f}) FROM o",
    "SELECT o.id FROM o WHERE EXISTS (SELECT 1 FROM e x WHERE {f} AND x.c = o.name)",
];

#[test]
fn lookups_fail_where_the_scan_fails() {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(&mut s, FAILING_SCHEMA);
    let mut g = Gen(0x9e37_79b9_7f4a_7c15);
    let (mut total, mut failed, mut looked_up, mut looked_up_and_failed) = (0, 0, 0, 0);
    let mut codes = std::collections::BTreeSet::new();
    for q in FAILING_QUERIES {
        for shape in SHAPES {
            for _ in 0..12 {
                let mut sql = q.replace("{c}", shape);
                for (hole, texts) in [("{k}", KEYS), ("{f}", FAILS), ("{p}", SAFE)] {
                    while sql.contains(hole) {
                        let text = fill(g.pick(texts), &mut g);
                        sql = sql.replacen(hole, &text, 1);
                    }
                }
                let (fast, read) = measured(&mut s, &sql, &[], false);
                let (slow, scanned) = measured(&mut s, &sql, &[], true);
                assert_eq!(fast, slow, "{sql}: lookup and scan differ");
                total += 1;
                looked_up += usize::from(read < scanned);
                if let Err(e) = &fast {
                    failed += 1;
                    looked_up_and_failed += usize::from(read < scanned);
                    codes.insert(e.split(' ').next().unwrap_or_default().to_owned());
                }
            }
        }
    }
    let seen = format!("{total} queries, {failed} failed, {looked_up} looked up, {looked_up_and_failed} both; {codes:?}");
    // Division by zero, bad text, overflow, square root of a negative number; nothing else.
    assert_eq!(codes, ["22003", "22012", "2201F", "22P02"].map(str::to_owned).into(), "{seen}");
    assert!(failed * 4 > total && looked_up * 5 > total && looked_up_and_failed * 50 > total, "{seen}");
}

#[test]
fn update_and_delete_look_up_numeric_and_collate_keys() {
    let (_db, mut s) = database();
    let mut run = |sql: &str, off: bool| {
        ok(&mut s, "BEGIN");
        let r = measured(&mut s, sql, &[], off);
        ok(&mut s, "ROLLBACK");
        r
    };
    for (table, cond) in [
        ("t", "id = 3"),
        ("t", "m = 1"),
        ("t", "m = 'NaN' AND id > 4"),
        ("t", "k = 3 AND q = 1.50"),
        ("coll", "id = 'k3'"),
        ("ling", "a = 'K1'"),
        ("ling", "b = 'k 2'"),
        ("ling", "c = 'K1'"),
    ] {
        let set = if table == "ling" { "a = 'z'" } else { "id = id" };
        for sql in [format!("UPDATE {table} SET {set} WHERE {cond} RETURNING *"), format!("DELETE FROM {table} WHERE {cond} RETURNING *")] {
            let (fast, read) = run(&sql, false);
            let (slow, scanned) = run(&sql, true);
            assert!(fast.as_ref().is_ok_and(|rows| !rows.is_empty()), "{sql}: {fast:?}");
            assert_eq!(fast, slow, "{sql}");
            assert!(read < scanned, "{sql}: read {read} of {scanned}");
        }
    }
    // As PostgreSQL, which runs the cheaper key condition first.
    for cond in ["10 / (id - 8) < 0 AND id = 3", "10 / (id - 8) < 0 AND q = 1.5"] {
        let (rows, _) = run(&format!("UPDATE t SET f = NULL WHERE {cond} RETURNING id"), false);
        assert_eq!(rows.map(|r| r.len()), Ok(1), "{cond}");
    }
}

#[test]
fn lookups_happen_where_a_key_decides() {
    let (_db, mut s) = database();
    let reads = |s: &mut Session, sql: &str| {
        let (fast, read) = measured(s, sql, &[], false);
        let (slow, scanned) = measured(s, sql, &[], true);
        assert_eq!(fast, slow, "{sql}");
        (read, scanned)
    };
    for sql in [
        "SELECT * FROM t WHERE id = 3",
        "SELECT * FROM t WHERE id = 3 AND 10 / (id - 8) > 0",
        "SELECT * FROM c WHERE a = 1 AND b = 'b1'",
        "SELECT * FROM coll WHERE x = 'x3'",
        "SELECT * FROM coll WHERE id = 'k3'",
        "SELECT * FROM ling WHERE a = 'k3'",
        "SELECT * FROM t WHERE m = 1",
        "SELECT * FROM t WHERE q IN (1.5, 2)",
        "SELECT * FROM m WHERE r = 2.5",
        "SELECT o.id, x.id FROM t o JOIN t x ON x.q = o.q WHERE o.id < 4",
        "SELECT * FROM p WHERE id = 6",
        "SELECT * FROM p2 WHERE id = 6",
        "SELECT * FROM h WHERE id = 6",
        "SELECT * FROM m WHERE q = 7",
        "SELECT o.id, (SELECT x.v FROM t x WHERE x.id = o.ref) FROM o",
        "SELECT o.id, x.id FROM o, LATERAL (SELECT x.id FROM t x WHERE x.id = o.ref) x",
        "SELECT o.id, x.id FROM o LEFT JOIN t x ON o.ref = x.id",
    ] {
        let (read, scanned) = reads(&mut s, sql);
        assert!(read < scanned, "{sql}: read {read} rows, as many as the scan's {scanned}");
    }
    for sql in [
        // A nullable key column, then a condition that can fail: the scan evaluates it on rows
        // whose key is NULL.
        "SELECT * FROM t WHERE k = 3 AND 10 / (id - 8) > 0",
        "SELECT * FROM t WHERE 10 / (id - 8) > 0 AND id = 3",
        "SELECT * FROM t WHERE m = 1 AND 10 / (id - 8) > 0",
        "SELECT * FROM t WHERE m = 1::float8",
        "SELECT * FROM t WHERE id + 0 = 3",
        "SELECT * FROM t WHERE id = 3 OR k = 1",
        "SELECT * FROM c WHERE b = 'b1'",
        "SELECT o.id, x.id FROM o FULL JOIN t x ON x.id = o.ref",
    ] {
        let (read, scanned) = reads(&mut s, sql);
        assert_eq!(read, scanned, "{sql}");
    }
}

/// The rows `sql` locks, as another session sees them: those `FOR UPDATE SKIP LOCKED` skips.
fn locked(db: &Arc<Database>, sql: &str, off: bool) -> (Outcome, Outcome) {
    let mut a = session(db);
    let mut b = session(db);
    ok(&mut a, "BEGIN");
    let (rows, _) = measured(&mut a, sql, &[], off);
    let free = exec(&mut b, "SELECT id FROM t ORDER BY id FOR UPDATE SKIP LOCKED", &[]);
    ok(&mut a, "ROLLBACK");
    (rows, free)
}

#[test]
fn for_update_locks_the_rows_the_scan_locks() {
    let (db, _s) = database();
    for sql in [
        "SELECT id FROM t WHERE id = 7 FOR UPDATE",
        "SELECT id FROM t WHERE id IN (3, 9, 44) FOR NO KEY UPDATE",
        "SELECT id FROM t WHERE k = 2 FOR UPDATE",
        "SELECT id FROM t WHERE k = 2 FOR UPDATE SKIP LOCKED LIMIT 2",
        "SELECT id FROM t WHERE id = ANY ('{1,2,3}') AND k = 1 FOR SHARE",
        "SELECT t.id FROM o JOIN t ON t.id = o.ref WHERE o.id < 6 FOR UPDATE",
        "SELECT t.id FROM o JOIN t ON t.id = o.ref WHERE o.id < 6 FOR UPDATE OF t",
        "SELECT o.id FROM o JOIN t ON t.id = o.ref WHERE o.id < 6 FOR UPDATE OF o",
    ] {
        assert_eq!(locked(&db, sql, false), locked(&db, sql, true), "{sql}");
    }
}

/// Fills `t` with `rows` rows and returns the rows each lookup reads.
fn reads_at(rows: usize) -> Vec<usize> {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(
        &mut s,
        &format!(
            "CREATE TABLE t (id serial PRIMARY KEY, k int, v text); CREATE INDEX ON t (k); INSERT INTO t (k, v) SELECT i % 1000, 'x' FROM generate_series(1, {rows}) i"
        ),
    );
    let n = rows / 2;
    [
        format!("SELECT v FROM t WHERE id = {n}"),
        format!("SELECT v FROM t WHERE id = {n} FOR UPDATE"),
        format!("SELECT a.v FROM t a JOIN t b ON b.id = a.id WHERE a.id = {n}"),
        format!("SELECT count(*) FROM t WHERE k = {}", n % 1000),
        format!("SELECT v FROM t WHERE id IN ({n}, {})", n + 1),
    ]
    .iter()
    .map(|sql| {
        let (out, read) = measured(&mut s, sql, &[], false);
        out.unwrap_or_else(|e| panic!("{sql}: {e}"));
        read
    })
    .collect()
}

#[test]
fn a_lookup_by_key_reads_the_same_rows_however_large_the_table() {
    let small = reads_at(1_000);
    let large = reads_at(16_000);
    // The non-unique `k` holds 1 row at 1,000 rows and 16 at 16,000: what it reads is what it
    // returns.
    assert_eq!(small, vec![1, 1, 2, 1, 2]);
    assert_eq!(large, vec![1, 1, 2, 16, 2]);
}
