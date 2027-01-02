//! EXPLAIN's structured formats and its plans for bound parameters; the text plans are in
//! `conformance/queries/explain_partitions.slt`.

use crate::support::setup;
use postgres::Client;

const TABLES: &str = "CREATE TABLE pt (id int, v text) PARTITION BY RANGE (id);
    CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
    CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (10) TO (20);
    CREATE TABLE pt3 PARTITION OF pt FOR VALUES FROM (20) TO (30);";

/// The rows of a simple-protocol EXPLAIN, one per line.
fn plan(c: &mut Client, sql: &str) -> String {
    let rows = c.simple_query(sql).expect(sql);
    let lines = rows.iter().filter_map(|m| if let postgres::SimpleQueryMessage::Row(r) = m { r.get(0) } else { None });
    lines.collect::<Vec<_>>().join("\n")
}

#[test]
fn json_plan_of_an_update() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let json = plan(&mut c, "EXPLAIN (COSTS OFF, FORMAT JSON) UPDATE pt SET v = 'x' WHERE id = 1");
    let expected = r#"[
  {
    "Plan": {
      "Node Type": "ModifyTable",
      "Operation": "Update",
      "Parallel Aware": false,
      "Async Capable": false,
      "Relation Name": "pt",
      "Alias": "pt",
      "Disabled": false,
      "Target Tables": [
        {
          "Relation Name": "pt1",
          "Alias": "pt_1"
        }
      ],
      "Plans": [
        {
          "Node Type": "Seq Scan",
          "Parent Relationship": "Outer",
          "Parallel Aware": false,
          "Async Capable": false,
          "Relation Name": "pt1",
          "Alias": "pt_1",
          "Disabled": false,
          "Filter": "(id = 1)"
        }
      ]
    }
  }
]"#;
    assert_eq!(json, expected);
}

#[test]
fn yaml_and_xml_plans() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let query = "SELECT * FROM pt WHERE id < 15 AND v = 'a\"b'";
    let yaml = plan(&mut c, &format!("EXPLAIN (COSTS OFF, FORMAT YAML) {query}"));
    let expected = r#"- Plan: 
    Node Type: "Append"
    Parallel Aware: false
    Async Capable: false
    Disabled: false
    Subplans Removed: 0
    Plans: 
      - Node Type: "Seq Scan"
        Parent Relationship: "Member"
        Parallel Aware: false
        Async Capable: false
        Relation Name: "pt1"
        Alias: "pt_1"
        Disabled: false
        Filter: "((id < 15) AND (v = 'a\"b'::text))"
      - Node Type: "Seq Scan"
        Parent Relationship: "Member"
        Parallel Aware: false
        Async Capable: false
        Relation Name: "pt2"
        Alias: "pt_2"
        Disabled: false
        Filter: "((id < 15) AND (v = 'a\"b'::text))""#;
    assert_eq!(yaml, expected);
    let xml = plan(&mut c, "EXPLAIN (COSTS OFF, FORMAT XML) SELECT * FROM pt WHERE id < 5");
    let expected = r#"<explain xmlns="http://www.postgresql.org/2009/explain">
  <Query>
    <Plan>
      <Node-Type>Seq Scan</Node-Type>
      <Parallel-Aware>false</Parallel-Aware>
      <Async-Capable>false</Async-Capable>
      <Relation-Name>pt1</Relation-Name>
      <Alias>pt</Alias>
      <Disabled>false</Disabled>
      <Filter>(id &lt; 5)</Filter>
    </Plan>
  </Query>
</explain>"#;
    assert_eq!(xml, expected);
}

#[test]
fn costs_are_shown_by_default() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let text = plan(&mut c, "EXPLAIN SELECT * FROM pt WHERE id = 1");
    assert!(text.starts_with("Seq Scan on pt1 pt  (cost="), "{text}");
    assert!(text.ends_with("\n  Filter: (id = 1)"), "{text}");
}

/// A parameter bound over the extended protocol is a constant of the plan.
#[test]
fn bound_parameters_prune() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM pt WHERE id = $1 AND v = $2";
    let rows = c.query(sql, &[&12_i32, &"a"]).expect(sql);
    let lines: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(lines, ["Seq Scan on pt2 pt", "  Filter: ((id = 12) AND (v = 'a'::text))"]);
}

/// Conditions, orders and aggregates whose plan PostgreSQL chooses by cost, or computes in a way
/// pgmem does not show, keep the single `Result` node.
#[test]
fn plans_that_depend_on_costs_are_not_shown() {
    let (_db, mut c) = setup();
    if std::env::var_os("PGMEM_TEST_DSN").is_some() {
        return;
    }
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute("CREATE TABLE ix (id int PRIMARY KEY, v text, n int); CREATE INDEX ON ix (n)").expect("CREATE");
    for query in [
        "SELECT * FROM ix ORDER BY id",
        "SELECT * FROM ix ORDER BY n DESC, v LIMIT 1",
        "SELECT count(*) FROM ix",
        "SELECT max(n) FROM ix WHERE v > 'a'",
        "SELECT max(v) FROM pt WHERE v = 'a'",
        "SELECT max(v) FROM pt WHERE id = 1 AND id = 2",
        "SELECT max(100) FROM pt",
        "SELECT min(1 + 2), max('a'::text) FROM pt WHERE id < 5",
        "SELECT bool_and(true), bool_or(false) FROM pt",
        "SELECT max(pi()) FROM pt",
        "SELECT max(100) FROM pt WHERE id > 100",
        "SELECT max(100) FROM pt WHERE false",
        "SELECT count(DISTINCT v) FROM pt",
        "SELECT string_agg(v, ',' ORDER BY v) FROM pt",
        "SELECT count(*) FROM pt HAVING count(*) > 1",
        "SELECT v, count(*) FROM pt GROUP BY v",
        "SELECT DISTINCT v FROM pt",
        "SELECT v, random() FROM pt ORDER BY v",
        "SELECT * FROM pt ORDER BY lower(v)",
        "SELECT * FROM pt LIMIT 1 + 1",
    ] {
        assert_eq!(plan(&mut c, &format!("EXPLAIN (COSTS OFF) {query}")), "Result", "{query}");
    }
}

/// So do conditions by which PostgreSQL prunes when the plan starts and pgmem does not: lists of
/// several, and comparisons inside another or of a value with two columns.
#[test]
fn plans_pruned_in_unknown_ways_at_the_start_are_not_shown() {
    let (_db, mut c) = setup();
    if std::env::var_os("PGMEM_TEST_DSN").is_some() {
        return;
    }
    c.batch_execute(
        "CREATE TABLE ev (at timestamptz, v int) PARTITION BY RANGE (at);
         CREATE TABLE ev1 PARTITION OF ev FOR VALUES FROM ('2000-01-01') TO ('2001-01-01');
         CREATE TABLE ev2 PARTITION OF ev FOR VALUES FROM ('2001-01-01') TO ('2999-01-01');",
    )
    .expect("CREATE");
    for condition in
        ["at IN (now(), now() - interval '1 day')", "at IN (at, now())", "now() BETWEEN at AND '2999-01-01'", "(at > now()) = true"]
    {
        assert_eq!(plan(&mut c, &format!("EXPLAIN (COSTS OFF) SELECT * FROM ev WHERE {condition}")), "Result", "{condition}");
    }
}

/// A bound parameter is a constant too, whose `max` PostgreSQL takes from the first row.
#[test]
fn aggregates_of_bound_parameters_are_not_shown() {
    let (_db, mut c) = setup();
    if std::env::var_os("PGMEM_TEST_DSN").is_some() {
        return;
    }
    c.batch_execute(TABLES).expect("CREATE");
    let sql = "EXPLAIN (COSTS OFF) SELECT max($1::int) FROM pt";
    let rows = c.query(sql, &[&12_i32]).expect(sql);
    let lines: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(lines, ["Result"]);
}

/// So is an argument whose call that is not immutable folding drops, or may drop.
#[test]
fn aggregates_of_calls_that_folding_may_drop_are_not_shown() {
    let (_db, mut c) = setup();
    if std::env::var_os("PGMEM_TEST_DSN").is_some() {
        return;
    }
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute("CREATE FUNCTION one(float8) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1'").expect("CREATE");
    for arg in [
        "CASE WHEN false THEN now() END",
        "CASE random() WHEN NULL THEN 1 END",
        "coalesce(1, random())",
        "random() * NULL",
        "random() * nullif(1, 1)",
        "one(random())",
    ] {
        assert_eq!(plan(&mut c, &format!("EXPLAIN (COSTS OFF) SELECT max({arg}) FROM pt")), "Result", "{arg}");
    }
}

/// PostgreSQL reads every row for a `max` of a constant when another aggregate needs them, with a
/// FILTER, and for a value that is not immutable, also when no partition is left.
#[test]
fn aggregates_of_constants_over_every_row() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let scan = "Aggregate\n  ->  Seq Scan on pt1 pt\n        Filter: (id < 5)";
    let empty = "Aggregate\n  ->  Result\n        One-Time Filter: false";
    for (query, expected) in [
        ("SELECT max(100), max(v) FROM pt WHERE id < 5", scan),
        ("SELECT max(100), count(*) FROM pt WHERE id < 5", scan),
        ("SELECT max(100) FILTER (WHERE v > 'a') FROM pt WHERE id < 5", scan),
        ("SELECT max(now()) FROM pt WHERE id < 5", scan),
        ("SELECT max(random()) FROM pt WHERE id < 5", scan),
        ("SELECT max(random() * 10) FROM pt WHERE id < 5", scan),
        ("SELECT max(now() - interval '1 day') FROM pt WHERE id < 5", scan),
        ("SELECT max(-(random() * 10)::int) FROM pt WHERE id < 5", scan),
        ("SELECT bool_and(NOT random() > 2) FROM pt WHERE id < 5", scan),
        ("SELECT max(greatest(random(), 0.5)) FROM pt WHERE id < 5", scan),
        ("SELECT max(coalesce(random(), 0)) FROM pt WHERE id < 5", scan),
        ("SELECT max(coalesce(random() * 10, 0) + 1) FROM pt WHERE id < 5", scan),
        ("SELECT max(CASE WHEN random() > 0.5 THEN 1 END) FROM pt WHERE id < 5", scan),
        ("SELECT max(CASE random() WHEN 0.5 THEN 1 ELSE 2 END) FROM pt WHERE id < 5", scan),
        ("SELECT max(ROW(1, 2)) FROM pt WHERE id < 5", scan),
        ("SELECT max(100), max(v) FROM pt WHERE id > 100", empty),
        ("SELECT max(now()) FROM pt WHERE id > 100", empty),
    ] {
        assert_eq!(plan(&mut c, &format!("EXPLAIN (COSTS OFF) {query}")), expected, "{query}");
    }
}

#[test]
fn structured_plans_of_sorted_and_aggregated_rows() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let json = plan(&mut c, "EXPLAIN (COSTS OFF, FORMAT JSON) SELECT count(*) FROM pt WHERE id = 100");
    let expected = r#"[
  {
    "Plan": {
      "Node Type": "Aggregate",
      "Strategy": "Plain",
      "Partial Mode": "Simple",
      "Parallel Aware": false,
      "Async Capable": false,
      "Disabled": false,
      "Plans": [
        {
          "Node Type": "Result",
          "Parent Relationship": "Outer",
          "Parallel Aware": false,
          "Async Capable": false,
          "Disabled": false,
          "One-Time Filter": "false"
        }
      ]
    }
  }
]"#;
    assert_eq!(json, expected);
    let query = "SELECT * FROM pt WHERE id < 5 ORDER BY v, id DESC";
    let json = plan(&mut c, &format!("EXPLAIN (COSTS OFF, FORMAT JSON) {query}"));
    assert!(json.contains("\n      \"Sort Key\": [\"pt.v\", \"pt.id DESC\"],\n"), "{json}");
    let yaml = plan(&mut c, &format!("EXPLAIN (COSTS OFF, FORMAT YAML) {query}"));
    assert!(yaml.contains("\n    Sort Key: \n      - \"pt.v\"\n      - \"pt.id DESC\"\n    Plans: \n"), "{yaml}");
    let xml = plan(&mut c, &format!("EXPLAIN (COSTS OFF, FORMAT XML) {query}"));
    let keys = "\n      <Sort-Key>\n        <Item>pt.v</Item>\n        <Item>pt.id DESC</Item>\n      </Sort-Key>\n";
    assert!(xml.contains(keys), "{xml}");
}

/// A bound LIMIT is a constant of the plan too: NULL limits nothing.
#[test]
fn bound_limits_are_constants() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let sql = "EXPLAIN (COSTS OFF) SELECT * FROM pt WHERE id = $1 LIMIT $2";
    for (limit, expected) in [
        (Some(3_i64), &["Limit", "  ->  Seq Scan on pt2 pt", "        Filter: (id = 12)"][..]),
        (None, &["Seq Scan on pt2 pt", "  Filter: (id = 12)"][..]),
    ] {
        let rows = c.query(sql, &[&12_i32, &limit]).expect(sql);
        let lines: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        assert_eq!(lines, expected);
    }
}

/// What `now()` leaves out when the plan starts follows the server's clock.
#[test]
fn partitions_left_when_the_plan_starts_follow_the_clock() {
    let (db, mut c) = setup();
    let Some(server) = db.server() else { return };
    c.batch_execute(
        "CREATE TABLE ev (at timestamptz) PARTITION BY RANGE (at);
         CREATE TABLE ev1 PARTITION OF ev FOR VALUES FROM ('2024-01-01') TO ('2024-02-01');
         CREATE TABLE ev2 PARTITION OF ev FOR VALUES FROM ('2024-02-01') TO ('2024-03-01');",
    )
    .expect("CREATE");
    for (now, left) in [(1_705_312_800, "ev1 ev_1"), (1_707_991_200, "ev2 ev_1")] {
        server.set_now(Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(now)));
        let text = plan(&mut c, "EXPLAIN (COSTS OFF) SELECT * FROM ev WHERE at BETWEEN now() AND now() + interval '1 hour'");
        let filter = "((at >= now()) AND (at <= (now() + '01:00:00'::interval)))";
        assert_eq!(text, format!("Append\n  Subplans Removed: 1\n  ->  Seq Scan on {left}\n        Filter: {filter}"));
    }
}

/// Times are not compared: pgmem shows zeros.
#[test]
fn times_are_shown_as_asked() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute("INSERT INTO pt VALUES (1, 'a'), (2, 'b'), (11, 'c')").expect("INSERT");
    let query = "SELECT * FROM pt WHERE id < 5 LIMIT 1";
    let text = plan(&mut c, &format!("EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF) {query}"));
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("Limit (actual time="), "{text}");
    assert!(lines[0].ends_with(" rows=1.00 loops=1)"), "{text}");
    assert!(lines[1].starts_with("  ->  Seq Scan on pt1 pt (actual time="), "{text}");
    assert!(lines[3].starts_with("Planning Time: ") && lines[4].starts_with("Execution Time: "), "{text}");
    let text = plan(&mut c, &format!("EXPLAIN (COSTS OFF, SUMMARY) {query}"));
    assert!(text.contains("\nPlanning Time: ") && !text.contains("Execution Time"), "{text}");
    let json = plan(&mut c, &format!("EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, FORMAT JSON) {query}"));
    for part in
        ["\n      \"Actual Startup Time\": ", "\n    \"Planning Time\": ", "\n    \"Triggers\": [\n    ],\n    \"Execution Time\": "]
    {
        assert!(json.contains(part), "{part} in {json}");
    }
}

/// (`explain_analyze.slt` has the other formats: pgmem has no type xml for this one's column.)
#[test]
fn analyzed_plan_in_xml() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute("INSERT INTO pt VALUES (1, 'a'), (11, 'b')").expect("INSERT");
    let sql = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF, FORMAT XML) SELECT * FROM pt WHERE id = 2";
    let expected = r#"<explain xmlns="http://www.postgresql.org/2009/explain">
  <Query>
    <Plan>
      <Node-Type>Seq Scan</Node-Type>
      <Parallel-Aware>false</Parallel-Aware>
      <Async-Capable>false</Async-Capable>
      <Relation-Name>pt1</Relation-Name>
      <Alias>pt</Alias>
      <Actual-Rows>0.00</Actual-Rows>
      <Actual-Loops>1</Actual-Loops>
      <Disabled>false</Disabled>
      <Filter>(id = 2)</Filter>
      <Rows-Removed-by-Filter>1</Rows-Removed-by-Filter>
    </Plan>
    <Triggers>
    </Triggers>
  </Query>
</explain>"#;
    assert_eq!(plan(&mut c, sql), expected);
}

/// The rows are those of the parameters' values, and of the transaction's own changes.
#[test]
fn analyze_counts_what_the_statement_sees() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute("INSERT INTO pt VALUES (1, 'a'), (2, 'b'), (11, 'c')").expect("INSERT");
    let mut t = c.transaction().expect("BEGIN");
    t.batch_execute("DELETE FROM pt WHERE id = 1; INSERT INTO pt VALUES (12, 'a'), (13, 'a')").expect("DML");
    let sql = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) SELECT * FROM pt WHERE id < $1 AND v = $2 LIMIT $3";
    let rows = t.query(sql, &[&15_i32, &"a", &1_i64]).expect(sql);
    let lines: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    let filter = "              Filter: ((id < 15) AND (v = 'a'::text))";
    let expected = [
        "Limit (actual rows=1.00 loops=1)",
        "  ->  Append (actual rows=1.00 loops=1)",
        "        ->  Seq Scan on pt1 pt_1 (actual rows=0.00 loops=1)",
        filter,
        "              Rows Removed by Filter: 1",
        "        ->  Seq Scan on pt2 pt_2 (actual rows=1.00 loops=1)",
        filter,
        "              Rows Removed by Filter: 1",
    ];
    assert_eq!(lines, expected);
}

/// A statement that fails shows its own error, and leaves nothing behind for the next one.
#[test]
fn analyze_of_a_failing_statement() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute("INSERT INTO pt VALUES (1, 'a')").expect("INSERT");
    let analyze = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)";
    for (statement, code) in [
        ("SELECT * FROM pt WHERE 1 / (id - 1) > 0", "22012"),
        ("UPDATE pt SET id = 100 WHERE id = 1", "23514"),
        ("SELECT * FROM pt WHERE id < 5 LIMIT -1", "2201W"),
    ] {
        let err = c.simple_query(&format!("{analyze} {statement}")).expect_err(statement);
        assert_eq!(err.code().map(postgres::error::SqlState::code), Some(code), "{statement}");
    }
    let text = plan(&mut c, &format!("{analyze} SELECT * FROM pt WHERE id = 1"));
    assert_eq!(text, "Seq Scan on pt1 pt (actual rows=1.00 loops=1)\n  Filter: (id = 1)");
}

/// What ANALYZE shows besides, of a sort or the triggers that ran, pgmem does not know.
#[test]
fn analyzed_plans_that_are_not_shown() {
    let (_db, mut c) = setup();
    if std::env::var_os("PGMEM_TEST_DSN").is_some() {
        return;
    }
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute(
        "INSERT INTO pt VALUES (1, 'a'), (2, 'b'), (11, 'c');
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN new; END';
         CREATE TABLE tr (id int); INSERT INTO tr VALUES (1);
         CREATE TRIGGER t BEFORE UPDATE ON tr FOR EACH ROW EXECUTE FUNCTION f();
         CREATE TABLE parent (id int PRIMARY KEY); CREATE TABLE child (id int REFERENCES parent);
         CREATE TABLE pk (id int PRIMARY KEY, v text) PARTITION BY RANGE (id);
         CREATE TABLE pk1 PARTITION OF pk FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (id);
         CREATE TABLE pk11 PARTITION OF pk1 FOR VALUES FROM (0) TO (5);
         CREATE TABLE fk (id int REFERENCES pk);
         INSERT INTO pk VALUES (1, 'x'), (2, 'x');",
    )
    .expect("CREATE");
    for (statement, rows) in [
        ("SELECT * FROM pt WHERE id < 5 ORDER BY v", 2),
        ("SELECT * FROM pt WHERE id < 5 FOR UPDATE SKIP LOCKED", 2),
        ("SELECT * FROM pt WHERE id = 1 ORDER BY id FETCH FIRST 1 ROW WITH TIES", 1),
        ("UPDATE tr SET id = 2 RETURNING id", 1),
        ("UPDATE child SET id = 1", 0),
        ("DELETE FROM parent", 0),
        ("UPDATE pk1 SET v = 'y' RETURNING id", 2),
        ("DELETE FROM pk11 WHERE v = 'y' RETURNING id", 2),
    ] {
        let text = plan(&mut c, &format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) {statement}"));
        assert_eq!(text, format!("Result (actual rows={rows}.00 loops=1)"), "{statement}");
    }
}

/// VERBOSE in the structured formats: the schema of each table and the columns each node returns.
#[test]
fn json_plan_of_a_verbose_delete() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app;
        CREATE TABLE app.pt (id int, v text) PARTITION BY RANGE (id);
        CREATE TABLE app.pt1 PARTITION OF app.pt FOR VALUES FROM (0) TO (10);
        CREATE TABLE app.pt2 PARTITION OF app.pt FOR VALUES FROM (10) TO (20);",
    )
    .expect("CREATE");
    let json = plan(&mut c, "EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) DELETE FROM app.pt WHERE id = 1 RETURNING v, id + 1");
    let expected = r#"[
  {
    "Plan": {
      "Node Type": "ModifyTable",
      "Operation": "Delete",
      "Parallel Aware": false,
      "Async Capable": false,
      "Relation Name": "pt",
      "Schema": "app",
      "Alias": "pt",
      "Disabled": false,
      "Output": ["pt_1.v", "(pt_1.id + 1)"],
      "Target Tables": [
        {
          "Relation Name": "pt1",
          "Schema": "app",
          "Alias": "pt_1"
        }
      ],
      "Plans": [
        {
          "Node Type": "Seq Scan",
          "Parent Relationship": "Outer",
          "Parallel Aware": false,
          "Async Capable": false,
          "Relation Name": "pt1",
          "Schema": "app",
          "Alias": "pt_1",
          "Disabled": false,
          "Output": ["pt_1.tableoid", "pt_1.ctid"],
          "Filter": "(pt_1.id = 1)"
        }
      ]
    }
  }
]"#;
    assert_eq!(json, expected);
}

/// A bound parameter in the select list is a constant of the plan, too.
#[test]
fn verbose_shows_bound_parameters() {
    let (_db, mut c) = setup();
    c.batch_execute(TABLES).expect("CREATE");
    let sql = "EXPLAIN (VERBOSE, COSTS OFF) SELECT id + $1, $2::text FROM pt WHERE id = $1";
    let rows = c.query(sql, &[&12_i32, &"a"]).expect(sql);
    let lines: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(lines, ["Seq Scan on public.pt2 pt", "  Output: (pt.id + 12), 'a'::text", "  Filter: (pt.id = 12)"]);
}

/// What a node returns is shown only where pgmem knows how PostgreSQL's planner leaves it.
#[test]
fn verbose_keeps_result_for_lists_it_does_not_know() {
    let (_db, mut c) = setup();
    if std::env::var_os("PGMEM_TEST_DSN").is_some() {
        return;
    }
    c.batch_execute(TABLES).expect("CREATE");
    c.batch_execute("CREATE TABLE gen (id int, twice int GENERATED ALWAYS AS (id * 2) VIRTUAL)").expect("CREATE");
    for query in [
        "SELECT pt FROM pt",
        "SELECT ctid FROM pt",
        "SELECT random() FROM pt",
        "SELECT * FROM gen",
        "SELECT count(*) FILTER (WHERE id > 1) FROM pt",
        "UPDATE pt SET v = DEFAULT",
        "UPDATE pt SET v = 'x' RETURNING old.v",
        "DELETE FROM pt RETURNING WITH (OLD AS o) o.id",
    ] {
        assert_eq!(plan(&mut c, &format!("EXPLAIN (VERBOSE, COSTS OFF) {query}")), "Result", "{query}");
    }
}
