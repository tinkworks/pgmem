use crate::support::{expect_code, setup};

fn assert_error(e: &postgres::Error, detail: &str) {
    let db = e.as_db_error().expect("database error");
    assert_eq!(db.message(), "duplicate key value violates unique constraint \"i\"");
    assert_eq!(db.detail(), Some(detail));
    assert_eq!(db.constraint(), Some("i"));
    assert_eq!(db.table(), Some("t"));
}

#[test]
fn unique_column_index_statement_error_detail() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int); CREATE UNIQUE INDEX i ON t (a); INSERT INTO t VALUES (1)").expect("setup");
    let e = expect_code(c.batch_execute("INSERT INTO t VALUES (1)"), "23505");
    assert_error(&e, "Key (a)=(1) already exists.");
}

#[test]
fn unique_expression_index_statement_error_detail() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int); CREATE UNIQUE INDEX i ON t ((a + 1)); INSERT INTO t VALUES (1)").expect("setup");
    let e = expect_code(c.batch_execute("INSERT INTO t VALUES (1)"), "23505");
    assert_error(&e, "Key ((a + 1))=(2) already exists.");
}
