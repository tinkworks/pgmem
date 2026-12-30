use crate::support::{TestDb, setup};
use postgres::Client;

fn fixture() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE users (id bigint PRIMARY KEY, name text NOT NULL);
         INSERT INTO users (id, name) VALUES (1, 'alice'), (2, 'bob'), (3, 'carol'), (4, 'dan')",
    )
    .expect("setup");
    (db, c)
}

#[test]
fn array_any_bigint() {
    let (_db, mut c) = fixture();
    let ids: Vec<i64> = vec![1, 3];
    let rows = c.query("SELECT id, name FROM users WHERE id = ANY($1::bigint[]) ORDER BY id", &[&ids]).expect("query");
    let got: Vec<(i64, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(got, vec![(1, "alice".to_owned()), (3, "carol".to_owned())]);
}

#[test]
fn array_any_text() {
    let (_db, mut c) = fixture();
    let names = vec!["bob", "dan"];
    let rows = c.query("SELECT id FROM users WHERE name = ANY($1::text[]) ORDER BY id", &[&names]).expect("query");
    let ids: Vec<i64> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, vec![2, 4]);
}

#[test]
fn array_empty_array_matches_nothing() {
    let (_db, mut c) = fixture();
    let got: i64 = c.query_one("SELECT count(*) FROM users WHERE id = ANY($1::bigint[])", &[&Vec::<i64>::new()]).expect("query").get(0);
    assert_eq!(got, 0);
}

#[test]
fn array_bigint_literal() {
    let (_db, mut c) = fixture();
    let rows = c.query("SELECT id FROM users WHERE id = ANY($1::bigint[]) ORDER BY id", &[&vec![2i64, 4]]).expect("query");
    let ids: Vec<i64> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, vec![2, 4]);
}

/// Bound and copied arrays take the column's type modifier, which RowDescription and
/// `pg_attribute` show.
#[test]
fn array_elements_take_the_columns_typmod() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE tm (v varchar(3)[], n numeric(10,2)[])").expect("create");
    c.execute("INSERT INTO tm (v) VALUES ($1)", &[&vec!["ab", "c  \u{20}"]]).expect("insert");
    let v: Vec<String> = c.query_one("SELECT v FROM tm", &[]).expect("query").get(0);
    assert_eq!(v, ["ab", "c  "]);
    let e = c.execute("INSERT INTO tm (v) VALUES ($1)", &[&vec!["abcd"]]).expect_err("too long");
    assert_eq!(e.code().map(postgres::error::SqlState::code), Some("22001"));
    let mut w = c.copy_in("COPY tm (n) FROM STDIN").expect("copy");
    std::io::Write::write_all(&mut w, b"{1.239,NULL,5}\n").expect("write");
    w.finish().expect("finish");
    let n: String = c.query_one("SELECT n::text FROM tm WHERE n IS NOT NULL", &[]).expect("query").get(0);
    assert_eq!(n, "{1.24,NULL,5.00}");
}

/// #547: an array of a domain over an array is read from text, converted to another one and kept apart
/// from an array of two dimensions.
#[test]
fn arrays_of_a_domain_over_an_array() {
    let (_db, mut c) = setup();
    c.batch_execute(
        r#"CREATE DOMAIN d AS integer[];
           CREATE DOMAIN d2 AS integer[];
           CREATE TABLE t (c d[]);
           INSERT INTO t VALUES (ARRAY['{1}'::d]);
           INSERT INTO t VALUES ('{"{1}"}');
           INSERT INTO t VALUES ('{"{1,2}","{3}"}');
           ALTER TABLE t ALTER COLUMN c TYPE d2[] USING c::d2[]"#,
    )
    .expect("setup");
    let rows: Vec<String> = c.query("SELECT c::text FROM t ORDER BY t.c", &[]).expect("query").iter().map(|r| r.get(0)).collect();
    assert_eq!(rows, [r#"{"{1}"}"#, r#"{"{1}"}"#, r#"{"{1,2}","{3}"}"#]);
    // Elements reach the client as arrays, also in the binary format.
    let first: Vec<Vec<i32>> = c.query("SELECT c[1]::integer[] FROM t ORDER BY c", &[]).expect("query").iter().map(|r| r.get(0)).collect();
    assert_eq!(first, [vec![1], vec![1], vec![1, 2]]);
}

/// `sql`'s rows as text, or its error as `SQLSTATE: message`.
fn shown(c: &mut Client, sql: &str) -> Result<Vec<String>, String> {
    let rows =
        c.simple_query(sql).map_err(|e| e.as_db_error().map_or(e.to_string(), |e| format!("{}: {}", e.code().code(), e.message())))?;
    let text = |r: &postgres::SimpleQueryRow| (0..r.len()).map(|i| r.get(i).unwrap_or("NULL").to_owned()).collect::<Vec<_>>().join(" | ");
    Ok(rows.iter().filter_map(|m| if let postgres::SimpleQueryMessage::Row(r) = m { Some(text(r)) } else { None }).collect())
}

/// An element of an array type is a sub-array, a NULL one too: `ARRAY[NULL::int[]]` is `{}`, not `{NULL}` (#763).
#[test]
fn array_of_null_arrays_is_empty() {
    let (_db, mut c) = setup();
    let mismatch = "2202E: multidimensional arrays must have array expressions with matching dimensions";
    c.batch_execute(
        "CREATE DOMAIN ints AS int[];
         CREATE TABLE a (id int, z int[]);
         INSERT INTO a VALUES (1, NULL), (2, '{}'), (3, '{1,2}');
         CREATE FUNCTION wrap(int[]) RETURNS int[] LANGUAGE sql AS 'SELECT ARRAY[$1]'",
    )
    .expect("setup");
    for (sql, want) in [
        ("SELECT ARRAY[NULL::int[]], ARRAY[NULL::int[], NULL], ARRAY[ARRAY[NULL::int[]]]", Ok("{} | {} | {}")),
        ("SELECT ARRAY[NULL::int[], '{}'::int[]], ARRAY[ARRAY[]::int[], NULL]", Ok("{} | {}")),
        ("SELECT cardinality(ARRAY[NULL::int[]]), 1 = ALL (ARRAY[NULL::int[]]), 1 = ANY (ARRAY[NULL::int[]])", Ok("0 | t | f")),
        ("SELECT ARRAY[NULL::int[]]::text[], wrap(NULL), wrap('{1}')", Ok("{} | {} | {{1}}")),
        // Elements that are no arrays, or of a domain over one, stay NULL.
        ("SELECT ARRAY[NULL::int], ARRAY[NULL]::int[], ARRAY[ARRAY[NULL::int]]", Ok("{NULL} | {NULL} | {{NULL}}")),
        ("SELECT ARRAY[NULL::ints], ARRAY[NULL::int2vector]", Ok("{NULL} | {NULL}")),
        ("SELECT string_agg(ARRAY[z]::text, ' ' ORDER BY id) FROM a", Ok("{} {} {{1,2}}")),
        ("SELECT ARRAY[NULL::int[], ARRAY[1]]", Err(mismatch)),
        ("SELECT ARRAY[ARRAY[1], NULL::int[]]", Err(mismatch)),
        ("SELECT ARRAY[z, ARRAY[1, 2]] FROM a WHERE id = 1", Err(mismatch)),
    ] {
        assert_eq!(shown(&mut c, sql), want.map(|w| vec![w.to_owned()]).map_err(str::to_owned), "{sql}");
    }
}

/// `op ALL` over an array of NULL arrays is true, so it leaves out no row, partition or outer join (#763).
#[test]
fn all_of_null_arrays_reaches_every_partition() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int, z int[]);
         INSERT INTO t VALUES (1, NULL), (30, NULL);
         CREATE TABLE ts (k timestamp, v int) PARTITION BY RANGE (k);
         CREATE TABLE ts1 PARTITION OF ts FOR VALUES FROM ('2024-01-01') TO ('2024-01-02');
         INSERT INTO ts VALUES ('2024-01-01', 1);
         CREATE TABLE i (k int, v int) PARTITION BY RANGE (k);
         CREATE TABLE i1 PARTITION OF i FOR VALUES FROM (0) TO (10);
         CREATE TABLE i2 PARTITION OF i FOR VALUES FROM (10) TO (20);
         INSERT INTO i VALUES (1, 1), (12, 1);
         CREATE TABLE m (k int, l int, v int) PARTITION BY RANGE (k, l);
         CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (1, 1) TO (5, 5);
         INSERT INTO m VALUES (2, 2, 1);
         CREATE TABLE r (k real, v int) PARTITION BY RANGE (k);
         CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (1) TO (5);
         INSERT INTO r VALUES (2, 1);
         CREATE TABLE b (k char(3), v int) PARTITION BY LIST (k);
         CREATE TABLE b1 PARTITION OF b FOR VALUES IN ('a');
         INSERT INTO b VALUES ('a', 1)",
    )
    .expect("setup");
    // UPDATE runs only on the partitions that pruning keeps.
    for (table, clause, rows) in [
        ("ts", "k < ALL (ARRAY[NULL::timestamp[]])", 1),
        ("i", "k < ALL (ARRAY[NULL::int[]])", 2),
        ("i", "k < ALL (ARRAY[NULL::int[], '{}'])", 2),
        ("i", "k < ALL (ARRAY[NULL::int[]]::int[])", 2),
        ("i", "NOT k = ANY (ARRAY[NULL::int[]])", 2),
        ("i", "k = ANY (ARRAY[NULL::int[]])", 0),
        ("i", "k < ALL (ARRAY[NULL::int])", 0),
        ("i", "k < ALL (ARRAY[ARRAY[NULL::int]])", 0),
        ("m", "k < ALL (ARRAY[NULL::int[]]) AND l = 2", 1),
        ("m", "k = 2 AND l < ALL (ARRAY[NULL::int[]])", 1),
        ("r", "k < ALL (ARRAY[NULL::real[]])", 1),
        ("b", "k <> ALL (ARRAY[NULL::char(3)[]])", 1),
    ] {
        let found = shown(&mut c, &format!("SELECT v FROM {table} WHERE {clause}")).expect(clause);
        assert_eq!(found.len(), rows, "SELECT {table} {clause}");
        let updated = shown(&mut c, &format!("UPDATE {table} SET v = v + 1 WHERE {clause} RETURNING v")).expect(clause);
        assert_eq!(updated.len(), rows, "UPDATE {table} {clause}");
    }
    for bound in [None, Some(Vec::<i32>::new())] {
        let updated = c.execute("UPDATE i SET v = 0 WHERE k < ALL (ARRAY[$1::int[]])", &[&bound]).expect("bound");
        assert_eq!(updated, 2, "{bound:?}");
    }
    let updated = c.execute("UPDATE i SET v = 0 FROM t WHERE t.id = 1 AND i.k < ALL (ARRAY[NULL, t.z])", &[]).expect("column");
    assert_eq!(updated, 2);
    // The condition is true for the NULL-extended row, so the join stays an outer one.
    let joined = shown(&mut c, "SELECT t.id, i.k FROM t LEFT JOIN i ON t.id = i.k WHERE i.k < ALL (ARRAY[NULL::int[]]) ORDER BY 1");
    assert_eq!(joined, Ok(vec!["1 | 1".to_owned(), "30 | NULL".to_owned()]));
    let plan = shown(&mut c, "EXPLAIN (COSTS OFF) SELECT * FROM i WHERE k < ALL (ARRAY[NULL::int[]])");
    let want = [
        "Append",
        "  ->  Seq Scan on i1 i_1",
        "        Filter: (k < ALL ('{}'::integer[]))",
        "  ->  Seq Scan on i2 i_2",
        "        Filter: (k < ALL ('{}'::integer[]))",
    ];
    assert_eq!(plan, Ok(want.map(str::to_owned).to_vec()));
}
