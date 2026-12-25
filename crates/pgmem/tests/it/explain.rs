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
