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

/// So do conditions by which PostgreSQL prunes when the plan starts and pgmem does not: rows, lists
/// of several, and comparisons inside another or of a value with two columns.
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
    for condition in [
        "(at, v) = (now(), 1)",
        "(at, v) = (date '2001-05-05', 1)",
        "(at, v) IN ((now(), 1))",
        "ROW(at) = ROW(now())",
        "at > now() OR (at, v) = (now(), 1)",
        "at IN (now(), now() - interval '1 day')",
        "at IN (at, now())",
        "now() BETWEEN at AND '2999-01-01'",
        "(at > now()) = true",
    ] {
        assert_eq!(plan(&mut c, &format!("EXPLAIN (COSTS OFF) SELECT * FROM ev WHERE {condition}")), "Result", "{condition}");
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
