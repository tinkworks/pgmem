use crate::support::{expect_code, setup};

/// A CHECK in CREATE TABLE rejects a bad INSERT with SQLSTATE 23514 and passes a good one through.
#[test]
fn check_violation_over_wire() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE inventory (id int PRIMARY KEY, qty int NOT NULL CHECK (qty > 0))").expect("create");
    c.execute("INSERT INTO inventory (id, qty) VALUES ($1, $2)", &[&1i32, &5i32]).expect("good insert");
    expect_code(c.execute("INSERT INTO inventory (id, qty) VALUES ($1, $2)", &[&2i32, &0i32]), "23514");
    let ids: Vec<i32> = c.query("SELECT id FROM inventory ORDER BY id", &[]).expect("select").iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, vec![1], "only the good row survived");
}

/// The constraint a failing statement names.
fn violated(c: &mut postgres::Client, sql: &str) -> String {
    let e = c.batch_execute(sql).expect_err(sql);
    let e = e.as_db_error().expect(sql);
    assert_eq!(e.code().code(), "23514", "{sql}");
    e.constraint().expect(sql).to_owned()
}

/// Of several failing CHECKs, the first by name (bytewise) is reported, not the first declared (#463).
#[test]
fn checks_run_in_name_order() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int CONSTRAINT z_check CHECK (a > 0), b int CONSTRAINT a_check CHECK (b > 0));
         INSERT INTO t VALUES (1, 1);",
    )
    .expect("create");
    assert_eq!(violated(&mut c, "INSERT INTO t VALUES (0, 0)"), "a_check");
    assert_eq!(violated(&mut c, "UPDATE t SET a = 0, b = 0"), "a_check");
    assert_eq!(violated(&mut c, "INSERT INTO t VALUES (0, 1)"), "z_check");

    c.batch_execute("ALTER TABLE t ADD CONSTRAINT \"B_check\" CHECK (b <> 0)").expect("add");
    assert_eq!(violated(&mut c, "INSERT INTO t VALUES (0, 0)"), "B_check");
    c.batch_execute("ALTER TABLE t RENAME CONSTRAINT z_check TO \"A_check\"").expect("rename");
    assert_eq!(violated(&mut c, "INSERT INTO t VALUES (0, 0)"), "A_check");

    c.batch_execute("CREATE TABLE k (CONSTRAINT \"0_k\" CHECK (a <> 0)) INHERITS (t)").expect("child");
    assert_eq!(violated(&mut c, "INSERT INTO k VALUES (0, 0)"), "0_k");
}

/// A domain's CHECKs run in name order too, after those of the domain it is over (#463).
#[test]
fn domain_checks_run_in_name_order() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN d AS int CONSTRAINT z_d CHECK (VALUE > 0) CONSTRAINT m_d CHECK (VALUE <> 0);
         CREATE TABLE dt (v d);",
    )
    .expect("create");
    assert_eq!(violated(&mut c, "SELECT 0::d"), "m_d");
    c.batch_execute("ALTER DOMAIN d ADD CONSTRAINT a_d CHECK (VALUE >= 1)").expect("add");
    assert_eq!(violated(&mut c, "SELECT 0::d"), "a_d");
    assert_eq!(violated(&mut c, "INSERT INTO dt VALUES (0)"), "a_d");

    c.batch_execute("CREATE DOMAIN e AS d CONSTRAINT \"0_e\" CHECK (VALUE > 5) CONSTRAINT \"00_e\" CHECK (VALUE > 4)")
        .expect("domain over a domain");
    assert_eq!(violated(&mut c, "SELECT 0::e"), "a_d");
    assert_eq!(violated(&mut c, "SELECT 2::e"), "00_e");
}

/// A typed literal of a domain (`d '-5'`) is checked as `'-5'::d` is, and the error names the domain
/// converted to, also when a domain under it refuses the value (#748).
#[test]
fn typed_literals_of_domains_are_checked() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN dint AS int CHECK (VALUE > 0);
         CREATE DOMAIN dsmall AS dint CHECK (VALUE < 10);
         CREATE DOMAIN dodd AS dsmall CHECK (VALUE % 2 = 1);
         CREATE TABLE dt (v dint);",
    )
    .expect("create");
    for (sql, domain, constraint) in [
        ("SELECT dint '-5'", "dint", "dint_check"),
        ("INSERT INTO dt VALUES (dint '-5')", "dint", "dint_check"),
        ("SELECT dsmall '-5'", "dsmall", "dint_check"),
        ("SELECT dsmall '50'", "dsmall", "dsmall_check"),
        ("SELECT dodd '-5'", "dodd", "dint_check"),
        ("SELECT '-5'::dsmall", "dsmall", "dint_check"),
        ("SELECT (dint '-5')::dsmall", "dint", "dint_check"),
    ] {
        let e = c.batch_execute(sql).expect_err(sql);
        let e = e.as_db_error().expect("database error");
        assert_eq!(e.code().code(), "23514", "{sql}");
        assert_eq!(e.message(), format!("value for domain {domain} violates check constraint \"{constraint}\""), "{sql}");
    }
    c.batch_execute("INSERT INTO dt VALUES (dint '5'), (dsmall '6')").expect("allowed values");
    let sum: i64 = c.query_one("SELECT sum(v) FROM dt", &[]).expect("sum").get(0);
    assert_eq!(sum, 11);
}
