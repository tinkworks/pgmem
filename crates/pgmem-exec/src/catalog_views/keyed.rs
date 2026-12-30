//! `pg_class` (and `pg_attribute`, `pg_proc`) rows made by OID (#427): every query of a schema tool's inspection, and every
//! lookup by OID of every relation, gives the same answer with and without them; and the catalog
//! rows made for those queries grow with the schema, not with its square. The rows every catalog
//! relation makes are counted.

use crate::session::{ServerClock, Session};
use pgmem_storage::Database;
use std::cell::Cell;
use std::fmt::Write as _;
use std::sync::Arc;

thread_local! {
    static OFF: Cell<bool> = const { Cell::new(false) };
    static MADE: Cell<usize> = const { Cell::new(0) };
}

pub(crate) fn disabled() -> bool {
    OFF.with(Cell::get)
}

/// Counts the rows a catalog relation made.
pub(crate) fn count<T>(rows: &pgmem_types::SqlResult<Vec<T>>) {
    let n = rows.as_ref().map_or(0, Vec::len);
    MADE.with(|m| m.set(m.get() + n));
}

fn session(db: &Arc<Database>) -> Session {
    Session::new(Arc::clone(db), Arc::new(ServerClock::default()), "postgres", "postgres", 1)
}

type Outcome = Result<Vec<String>, String>;

fn exec(s: &mut Session, sql: &str) -> Outcome {
    let mut out = Vec::new();
    for stmt in pgmem_parse::parse(sql).map_err(|e| format!("parse {sql}: {}", e.message))? {
        let r = s.execute(&stmt, &[], &[]).map_err(|e| format!("{} {}", e.code, e.message))?;
        out.extend(r.rows.iter().map(|row| format!("{row:?}")));
    }
    Ok(out)
}

fn ok(s: &mut Session, sql: &str) -> Vec<String> {
    exec(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// The outcome of `sql` with rows made by OID (`off` false) or the whole relation made, and the
/// catalog rows made.
fn measured(s: &mut Session, sql: &str, off: bool) -> (Outcome, usize) {
    OFF.with(|o| o.set(off));
    MADE.with(|m| m.set(0));
    let out = exec(s, sql);
    OFF.with(|o| o.set(false));
    (out, MADE.with(Cell::get))
}

/// The answer of `sql` made both ways, which must agree.
fn same(s: &mut Session, sql: &str) -> Outcome {
    let (keyed, _) = measured(s, sql, false);
    let (whole, _) = measured(s, sql, true);
    assert_eq!(keyed, whole, "{sql}");
    keyed
}

/// The queries of pgmig's `inspect`, with their names (`crates/pgmem/tests/it/catalog_inspect.sql`).
fn inspect_queries() -> Vec<(&'static str, &'static str)> {
    let mut name = "";
    let mut out = Vec::new();
    for line in include_str!("../../../pgmem/tests/it/catalog_inspect.sql").lines() {
        match line.strip_prefix("-- ") {
            Some(n) => name = n,
            None => out.push((name, line)),
        }
    }
    out
}

/// pgmig's lookup of the sequence a column default names, one query per column.
fn sequence_lookup(literal: &str) -> String {
    format!(
        "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = to_regclass('{literal}')"
    )
}

/// Relations of every kind `pg_class` has rows for.
const SCHEMA: &str = "
    CREATE SCHEMA app;
    CREATE TABLE app.a (id serial PRIMARY KEY, v text, n numeric CHECK (n > 0));
    CREATE TABLE app.b (id bigserial PRIMARY KEY, a_id int4 REFERENCES app.a (id), w varchar(20) UNIQUE);
    CREATE INDEX b_w_lower ON app.b (lower(w));
    CREATE UNLOGGED TABLE app.u (x int4);
    CREATE TABLE app.p (id int4, part int4) PARTITION BY LIST (part);
    CREATE TABLE app.p1 PARTITION OF app.p FOR VALUES IN (1);
    CREATE INDEX ON app.p (id);
    CREATE TABLE app.h (id int4);
    CREATE TABLE app.hc (extra int4) INHERITS (app.h);
    CREATE VIEW app.v AS SELECT id, v FROM app.a;
    CREATE MATERIALIZED VIEW app.mv AS SELECT id FROM app.a;
    CREATE SEQUENCE app.s INCREMENT 5;
    CREATE TYPE app.pair AS (x int4, y text);
    CREATE ROLE someone;
    ALTER TABLE app.u OWNER TO someone;
    GRANT SELECT ON app.a TO someone;
    ALTER TABLE app.b ENABLE ROW LEVEL SECURITY;
    CREATE TEMP TABLE scratch (q int4);
";

#[test]
fn rows_by_oid_are_the_relations_rows() {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(&mut s, SCHEMA);
    let oids = ok(&mut s, "SELECT oid::int8 FROM pg_class ORDER BY oid");
    assert!(oids.len() > 80, "{}", oids.len());
    for o in oids.iter().map(|r| r.trim_start_matches("[Int8(").trim_end_matches(")]")) {
        let got = same(&mut s, &format!("SELECT * FROM pg_class WHERE oid = {o}::oid"));
        assert_eq!(got.map(|r| r.len()), Ok(1), "{o}");
        let got = same(&mut s, &format!("SELECT relname, relkind FROM pg_class c WHERE {o}::oid = c.oid AND c.relkind <> 'x'"));
        assert_eq!(got.map(|r| r.len()), Ok(1), "{o}");
    }
    for literal in
        ["app.a", "app.b_w_lower", "app.s", "app.v", "app.mv", "app.pair", "app.p", "app.p1", "pg_class", "nope", "app.nope", "scratch"]
    {
        assert_eq!(same(&mut s, &sequence_lookup(literal)).map(|r| r.len()), Ok(usize::from(!literal.contains("nope"))), "{literal}");
    }
    for sql in [
        "SELECT * FROM pg_class WHERE oid = 0",
        "SELECT * FROM pg_class WHERE oid = NULL",
        "SELECT * FROM pg_class WHERE oid = 'app.a'::regclass AND relname = 'b'",
        "SELECT relname FROM pg_class WHERE oid = 'app.a'::regclass AND 1 / relnatts = 0",
        "SELECT relname FROM pg_class WHERE relnatts > 0 AND oid = to_regclass('app.a')",
        "SELECT relname FROM pg_class WHERE relname::text = 'a' OR oid = to_regclass('app.b')",
        "SELECT relname, (SELECT c.relname FROM pg_class c WHERE c.oid = i.indrelid) FROM pg_index i JOIN pg_class x ON x.oid = i.indexrelid ORDER BY 1",
        "SELECT a.attname, (SELECT relname FROM pg_class c WHERE c.oid = a.attrelid) FROM pg_attribute a WHERE a.attnum > 0 ORDER BY 1, 2",
        "SELECT d.refobjid::regclass::text, (SELECT relkind FROM pg_class WHERE oid = d.objid) FROM pg_depend d WHERE d.classid = 'pg_class'::regclass ORDER BY 1, 2",
        "SELECT c.relname, (SELECT count(*) FROM pg_class c2 WHERE c2.oid = c.oid) FROM pg_class c WHERE c.relnamespace = 'app'::regnamespace ORDER BY 1",
    ] {
        same(&mut s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // `pg_attribute` by relation and `pg_proc` by OID, builtin rows and the user's.
    ok(&mut s, "CREATE FUNCTION app.f(int4) RETURNS int4 LANGUAGE sql AS 'SELECT $1'");
    for rel in
        ["app.a", "app.v", "app.mv", "app.s", "app.b_w_lower", "app.pair", "app.p1", "scratch", "pg_class", "information_schema.tables"]
    {
        let sql = format!("SELECT * FROM pg_attribute WHERE attrelid = '{rel}'::regclass");
        let (out, made) = measured(&mut s, &sql, false);
        assert_eq!(same(&mut s, &sql), out, "{rel}");
        assert!(out.is_ok_and(|r| !r.is_empty() && r.len() == made), "{rel}: {made} rows made");
    }
    // 13276: information_schema._pg_truetypid.
    for f in ["'app.f(int4)'::regprocedure", "'pg_catalog.lower(text)'::regprocedure", "13276::oid"] {
        let sql = format!("SELECT * FROM pg_proc WHERE oid = {f}");
        assert_eq!(same(&mut s, &sql).map(|r| r.len()), Ok(1), "{f}");
        assert_eq!(measured(&mut s, &sql, false).1, 1, "{f}");
    }
    // A lookup made for each row of the enclosing query reads the relation, made once.
    let whole = measured(&mut s, "SELECT relname FROM pg_class", false).1;
    let indexes = measured(&mut s, "SELECT * FROM pg_index", false).1;
    let sql = "SELECT (SELECT relname FROM pg_class c WHERE c.oid = i.indexrelid) FROM pg_index i, generate_series(1, 5)";
    let (out, made) = measured(&mut s, sql, false);
    let lookups = out.map(|r| r.len()).unwrap_or_default();
    let by_oid = super::cache::LOOKUPS_BY_OID;
    assert!(lookups > by_oid && made <= whole + indexes + by_oid, "{made} rows made for {lookups} lookups, {whole} in pg_class");
    // An error is the whole relation's: in the row it is raised for.
    assert_eq!(
        same(&mut s, "SELECT relname FROM pg_class WHERE oid = 'app.a'::regclass AND 1 / (relnatts - 3) = 0"),
        Err("22012 division by zero".into())
    );
    // In a transaction, the relations it made and dropped.
    ok(&mut s, "BEGIN; CREATE TABLE app.later (x int4); DROP TABLE app.u");
    assert_eq!(same(&mut s, &sequence_lookup("app.later")).map(|r| r.len()), Ok(1));
    assert_eq!(same(&mut s, &sequence_lookup("app.u")).map(|r| r.len()), Ok(0));
    ok(&mut s, "ROLLBACK");
}

#[test]
fn each_lookup_of_a_query_makes_its_row() {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(&mut s, SCHEMA);
    for (sql, rows, most) in [
        (
            "SELECT a.relname, b.relname FROM pg_class a, pg_class b WHERE a.oid = to_regclass('app.a') AND b.oid = to_regclass('app.b')",
            1,
            2,
        ),
        (
            "SELECT a.relname, b.relname FROM pg_class a LEFT JOIN pg_class b ON b.oid = to_regclass('app.b') WHERE a.oid = 'app.a'::regclass",
            1,
            2,
        ),
        (
            "SELECT a.relname, b.relname FROM pg_class a LEFT JOIN pg_class b ON b.oid = to_regclass('nope') WHERE a.oid = 'app.a'::regclass",
            1,
            1,
        ),
        (
            "SELECT relname FROM pg_class WHERE oid = 'app.a'::regclass UNION ALL SELECT relname FROM pg_class WHERE oid = 'app.s'::regclass",
            2,
            2,
        ),
        (
            "SELECT (SELECT relkind FROM pg_class WHERE oid = 'app.v'::regclass), (SELECT relkind FROM pg_class WHERE oid = 'app.mv'::regclass)",
            1,
            2,
        ),
    ] {
        assert_eq!(same(&mut s, sql).map(|r| r.len()), Ok(rows), "{sql}");
        let made = measured(&mut s, sql, false).1;
        assert!(made <= most, "{sql}: {made} rows made");
    }
}

/// `to_regclass` fails for a name of too many parts or in another database (#435): in the row it is
/// called for, not when the conditions are read.
#[test]
fn a_lookup_that_fails_fails_where_the_query_has_it() {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(&mut s, SCHEMA);
    ok(&mut s, "CREATE TABLE names (n text); INSERT INTO names VALUES ('app.a'), ('a.b.c.d')");
    let too_many = Err("42601 improper relation name (too many dotted names): a.b.c.d".to_owned());
    for (sql, expected) in [
        ("SELECT relname FROM pg_class WHERE oid = to_regclass('a.b.c.d')", &too_many),
        ("SELECT relname FROM pg_class WHERE relname = 'nope' AND oid = to_regclass('a.b.c.d')", &Ok(Vec::new())),
        ("SELECT c.relkind FROM names JOIN pg_class c ON c.oid = to_regclass(n)", &too_many),
        ("SELECT c.relkind FROM names JOIN pg_class c ON n = 'app.nope' AND c.oid = to_regclass(n)", &Ok(Vec::new())),
    ] {
        assert_eq!(&same(&mut s, sql), expected, "{sql}");
    }
    let found = same(&mut s, "SELECT c.relkind FROM names JOIN pg_class c ON n = 'app.a' AND c.oid = to_regclass(n)");
    assert_eq!(found.map(|r| r.len()), Ok(1));
}

/// The issue's schema: `n` tables, each with a bigserial key, text, timestamptz and numeric
/// columns, a foreign key to the table before it, and an index.
fn tables(n: usize) -> String {
    let mut s = String::new();
    for i in 1..=n {
        let fk = if i > 1 { format!(", prev_id bigint REFERENCES t{:04} (id)", i - 1) } else { String::new() };
        let _ = write!(
            s,
            "CREATE TABLE t{i:04} (id bigserial PRIMARY KEY, name text NOT NULL, created_at timestamptz NOT NULL DEFAULT now(), amount numeric(12,2){fk});
             CREATE INDEX t{i:04}_name_idx ON t{i:04} (name);"
        );
    }
    s
}

/// The catalog rows made by one of pgmig's sequence lookups, and by all of its `inspect`
/// (every query once, then a lookup for each table's sequence), on `n` tables.
fn inspect_work(n: usize) -> (usize, usize) {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(&mut s, &format!("BEGIN; {}; COMMIT", tables(n)));
    ok(&mut s, "SET search_path = pg_catalog");
    let (one, lookup) = measured(&mut s, &sequence_lookup("public.t0001_id_seq"), false);
    assert_eq!(one.map(|r| r.len()), Ok(1));
    let mut total = 0;
    for (name, sql) in inspect_queries() {
        let (out, made) = measured(&mut s, sql, false);
        out.unwrap_or_else(|e| panic!("{name}: {e}"));
        total += made;
    }
    for i in 1..=n {
        let (out, made) = measured(&mut s, &sequence_lookup(&format!("public.t{i:04}_id_seq")), false);
        assert_eq!(out.map(|r| r.len()), Ok(1));
        total += made;
    }
    (lookup, total)
}

#[test]
fn inspect_grows_with_the_schema_not_its_square() {
    let (small_lookup, small) = inspect_work(100);
    let (large_lookup, large) = inspect_work(1_000);
    // A lookup makes the one `pg_class` row and `pg_namespace` (the builtin schemas and public).
    assert_eq!((small_lookup, large_lookup), (5, 5));
    // Ten times the tables, about ten times the rows (34,359 and 333,159). When each lookup made
    // the whole of `pg_class` (5,068 rows at 1,000 tables), the lookups alone made 5 million.
    assert!(large <= small * 11, "{small} rows at 100 tables, {large} at 1,000");
}

#[test]
fn inspect_answers_the_same_with_rows_by_oid() {
    let db = Arc::new(Database::new());
    let mut s = session(&db);
    ok(&mut s, &tables(30));
    ok(&mut s, SCHEMA);
    ok(&mut s, "SET search_path = pg_catalog");
    for (name, sql) in inspect_queries() {
        same(&mut s, sql).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    for i in 1..=30 {
        assert_eq!(same(&mut s, &sequence_lookup(&format!("public.t{i:04}_id_seq"))).map(|r| r.len()), Ok(1));
    }
}
