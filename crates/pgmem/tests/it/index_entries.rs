//! A row's entries in indexes that enforce nothing: storing the row computes their expressions and
//! predicates, and fails when they do (#853).

use crate::support::{expect_code, message, setup, text_value};
use postgres::Client;

/// Each statement fails with 22012, and `t` still has `rows` rows.
fn all_divide_by_zero(c: &mut Client, statements: &[&str], rows: &str) {
    for sql in statements {
        let e = c.batch_execute(sql).expect_err(sql);
        assert_eq!(message(&e), "division by zero", "{sql}");
        expect_code(Err::<(), _>(e), "22012");
    }
    assert_eq!(text_value(c, "SELECT count(*)::text FROM t").as_deref(), Some(rows));
}

#[test]
fn an_index_expression_that_fails_refuses_the_row() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, a int); CREATE INDEX ON t ((10 / a)); INSERT INTO t VALUES (1, 1);
         CREATE TABLE s (id int, a int); INSERT INTO s VALUES (1, 0), (2, 0)",
    )
    .expect("setup");
    all_divide_by_zero(
        &mut c,
        &[
            "INSERT INTO t VALUES (2, 0)",
            "INSERT INTO t SELECT id + 1, a FROM s",
            "INSERT INTO t VALUES (2, 0) ON CONFLICT DO NOTHING",
            "INSERT INTO t VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET a = 0",
            "UPDATE t SET a = 0",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = s.a",
            "MERGE INTO t USING s ON t.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.a)",
        ],
        "1",
    );
    // A row that is skipped gets no entry, and NULL does not fail.
    c.batch_execute("INSERT INTO t VALUES (1, 0) ON CONFLICT DO NOTHING; INSERT INTO t VALUES (3, NULL)").expect("no failing entry");
}

#[test]
fn an_index_predicate_is_computed_before_the_expressions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int, b int); CREATE INDEX ON t (a) WHERE 10 / a > 0; CREATE INDEX ON t ((10 / b)) WHERE a > 5;
         INSERT INTO t VALUES (1, 0)",
    )
    .expect("the predicate leaves the row out");
    all_divide_by_zero(&mut c, &["INSERT INTO t VALUES (0, 1)", "UPDATE t SET a = 0", "UPDATE t SET a = 6"], "1");
}

#[test]
fn a_partition_computes_its_index_entries() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (k int, a int) PARTITION BY LIST (k); CREATE INDEX ON t ((10 / a));
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1); CREATE TABLE t2 PARTITION OF t FOR VALUES IN (2);
         CREATE INDEX ON t2 ((10 / (a - 1))); INSERT INTO t VALUES (1, 1)",
    )
    .expect("setup");
    // The last one moves the row to the partition with an index of its own.
    all_divide_by_zero(
        &mut c,
        &["INSERT INTO t VALUES (1, 0)", "INSERT INTO t1 VALUES (1, 0)", "UPDATE t SET a = 0", "UPDATE t SET k = 2"],
        "1",
    );
}

#[test]
fn a_referential_action_computes_index_entries() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE t (a int REFERENCES p ON UPDATE CASCADE); CREATE INDEX ON t ((10 / a)); INSERT INTO t VALUES (1)",
    )
    .expect("setup");
    all_divide_by_zero(&mut c, &["UPDATE p SET id = 0"], "1");
}

#[test]
fn copy_computes_index_entries() {
    use std::io::Write;
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int); CREATE INDEX ON t ((10 / a))").expect("setup");
    let mut w = c.copy_in("COPY t FROM STDIN").expect("COPY");
    w.write_all(b"1\n0\n").expect("rows");
    expect_code(w.finish(), "22012");
}

/// Indexes get their entries in the order of their creation, so that of the first failing one is reported.
#[test]
fn the_oldest_failing_index_is_reported() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE u (a int, b int); CREATE UNIQUE INDEX ON u (a); CREATE INDEX ON u ((10 / b)); INSERT INTO u VALUES (1, 1);
         CREATE TABLE v (a int, b int); CREATE INDEX ON v ((10 / b)); CREATE UNIQUE INDEX ON v (a); INSERT INTO v VALUES (1, 1)",
    )
    .expect("setup");
    expect_code(c.batch_execute("INSERT INTO u VALUES (1, 0)"), "23505");
    expect_code(c.batch_execute("INSERT INTO v VALUES (1, 0)"), "22012");
    // CHECK constraints come first.
    c.batch_execute("ALTER TABLE v ADD CHECK (b <> 0)").expect("CHECK");
    expect_code(c.batch_execute("INSERT INTO v VALUES (1, 0)"), "23514");
}

/// An UPDATE that changes no indexed column adds no entries (HOT). A BRIN index does not count.
#[test]
fn an_update_of_other_columns_computes_no_entries() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN $1; END';
         CREATE TABLE t (a int, b int, c int, d int); CREATE INDEX ON t (f(a)); CREATE INDEX ON t (b);
         CREATE INDEX ON t USING brin (c); INSERT INTO t VALUES (1, 1, 1, 1);
         CREATE OR REPLACE FUNCTION f(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN $1 / 0; END'",
    )
    .expect("setup");
    c.batch_execute("UPDATE t SET d = 2; UPDATE t SET c = 2; UPDATE t SET a = 1").expect("no indexed column changes");
    expect_code(c.batch_execute("UPDATE t SET b = 2"), "22012");
    expect_code(c.batch_execute("UPDATE t SET a = 2"), "22012");
}

/// The expression keeps the functions it was created with, whatever the search path is.
#[test]
fn an_index_expression_does_not_depend_on_the_search_path() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s; CREATE FUNCTION s.f(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 10 / $1';
         SET search_path = s, public; CREATE TABLE public.t (a int); CREATE INDEX ON public.t (f(a)); SET search_path = ''",
    )
    .expect("setup");
    c.batch_execute("INSERT INTO public.t VALUES (1)").expect("insert");
    expect_code(c.batch_execute("INSERT INTO public.t VALUES (0)"), "22012");
}

/// So do the rows that a referential action changes (#864), whether the statement is a transaction of its own or not.
#[test]
fn a_referential_action_reports_the_oldest_failing_index() {
    let (_db, mut c) = setup();
    // The action gives the row (1, 1, 0) the key of the first row, and an entry that divides by zero.
    let table = "DROP TABLE IF EXISTS t, p; CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE t (a int REFERENCES p ON DELETE SET NULL, k int, b int); INSERT INTO t VALUES (NULL, 1, 1), (1, 1, 0)";
    let computed = "CREATE INDEX ON t ((10 / coalesce(a, b)))";
    let enforced = [
        ("CREATE UNIQUE INDEX one ON t (k) WHERE a IS NULL", "23505"),
        ("CREATE UNIQUE INDEX one ON t (k, coalesce(a, 0))", "23505"),
        ("ALTER TABLE t ADD CONSTRAINT one UNIQUE NULLS NOT DISTINCT (a, k)", "23505"),
        ("ALTER TABLE t ADD CONSTRAINT one EXCLUDE USING btree (k WITH =) WHERE (a IS NULL)", "23P01"),
    ];
    for (index, code) in enforced {
        for (first, second, expected) in [(index, computed, code), (computed, index, "22012"), (index, "", code)] {
            c.batch_execute(&format!("{table}; {first}; {second}")).expect(index);
            expect_code(c.batch_execute("DELETE FROM p"), expected);
            c.batch_execute("BEGIN").expect("BEGIN");
            expect_code(c.batch_execute("DELETE FROM p"), expected);
            c.batch_execute("ROLLBACK").expect("ROLLBACK");
        }
    }
}

/// An action meets the rows it changed before, and what a BEFORE trigger left of them.
#[test]
fn a_referential_action_checks_the_keys_of_each_row() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1), (2);
         CREATE TABLE t (a int REFERENCES p ON UPDATE CASCADE ON DELETE SET NULL, k int);
         CREATE UNIQUE INDEX one ON t (k, (a IS NULL)); INSERT INTO t VALUES (1, 1), (2, 2), (NULL, 3)",
    )
    .expect("setup");
    c.batch_execute("UPDATE p SET id = id + 10; BEGIN; DELETE FROM p; ROLLBACK").expect("the keys differ");
    c.batch_execute("DROP INDEX one; UPDATE t SET k = 1 WHERE k = 2; CREATE UNIQUE INDEX one ON t (k) WHERE a IS NULL").expect("index");
    expect_code(c.batch_execute("DELETE FROM p"), "23505");
    // The trigger deletes the row that the action has given the key before.
    c.batch_execute(
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN DELETE FROM t WHERE a IS NULL AND k = NEW.k; RETURN NEW; END';
         CREATE TRIGGER b BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION f(); DELETE FROM p",
    )
    .expect("the key is free");
    assert_eq!(text_value(&mut c, "SELECT string_agg(k::text, ',' ORDER BY k) FROM t").as_deref(), Some("1,3"));
}

/// An exclusion constraint has its place among the indexes too (#864).
#[test]
fn an_exclusion_constraint_is_checked_in_the_order_of_creation() {
    let (_db, mut c) = setup();
    let exclude = "ALTER TABLE t ADD CONSTRAINT x EXCLUDE USING btree (a WITH =)";
    let others = [("CREATE INDEX ON t ((10 / b))", "22012"), ("CREATE UNIQUE INDEX ON t (c)", "23505")];
    for (other, code) in others {
        for (first, second, expected) in [(exclude, other, "23P01"), (other, exclude, code)] {
            c.batch_execute(&format!(
                "DROP TABLE IF EXISTS t; CREATE TABLE t (a int, b int, c int); {first}; {second};
                 INSERT INTO t VALUES (1, 1, 1), (2, 2, 2)"
            ))
            .expect(other);
            for sql in [
                "INSERT INTO t VALUES (1, 0, 1)",
                "UPDATE t SET a = 1, b = 0, c = 1 WHERE a = 2",
                "MERGE INTO t USING (VALUES (1)) s (v) ON false WHEN NOT MATCHED THEN INSERT VALUES (1, 0, 1)",
            ] {
                expect_code(c.batch_execute(sql), expected);
            }
        }
    }
    // ON CONFLICT DO NOTHING looks for conflicts before it computes an entry.
    c.batch_execute("INSERT INTO t VALUES (1, 0, 1) ON CONFLICT DO NOTHING").expect("skipped");
}

/// `ALTER INDEX ... RENAME` renames the exclusion constraint too, which still refuses rows (#896).
#[test]
fn an_exclusion_constraint_is_checked_after_its_index_is_renamed() {
    let (_db, mut c) = setup();
    for deferrable in ["", "DEFERRABLE"] {
        c.batch_execute(&format!(
            "DROP TABLE IF EXISTS t; CREATE TABLE t (a int, CONSTRAINT x EXCLUDE USING btree (a WITH =) {deferrable});
             ALTER INDEX x RENAME TO y"
        ))
        .expect("renamed");
        expect_code(c.batch_execute("INSERT INTO t VALUES (1), (1)"), "23P01");
        c.batch_execute("INSERT INTO t VALUES (1), (2)").expect("no conflict");
        expect_code(c.batch_execute("UPDATE t SET a = 1 WHERE a = 2"), "23P01");
        let name = "SELECT conname::text FROM pg_constraint WHERE conrelid = 't'::regclass AND contype = 'x'";
        assert_eq!(text_value(&mut c, name).as_deref(), Some("y"));
        expect_code(c.batch_execute("DROP INDEX y"), "2BP01");
        c.batch_execute("ALTER TABLE t DROP CONSTRAINT y; INSERT INTO t VALUES (1)").expect("dropped");
    }
}

/// `ALTER INDEX ... RENAME` refuses the name of another constraint of the table when the index has
/// a constraint, which would get the name too (#908).
#[test]
fn a_constraints_index_does_not_take_the_name_of_another_constraint() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int, n int CONSTRAINT nn NOT NULL, u int CONSTRAINT uq UNIQUE, CONSTRAINT ck CHECK (a > 0),
             CONSTRAINT x EXCLUDE USING btree (a WITH =), CONSTRAINT pk PRIMARY KEY (n));
         CREATE INDEX plain ON t (a)",
    )
    .expect("setup");
    for (index, name) in [("x", "ck"), ("pk", "ck"), ("uq", "ck"), ("uq", "nn")] {
        let sql = format!("ALTER INDEX {index} RENAME TO {name}");
        let e = c.batch_execute(&sql).expect_err(&sql);
        assert_eq!(message(&e), format!("constraint \"{name}\" for relation \"t\" already exists"), "{sql}");
        expect_code(Err::<(), _>(e), "42710");
    }
    expect_code(c.batch_execute("ALTER INDEX uq RENAME TO pk"), "42P07");
    c.batch_execute("ALTER INDEX plain RENAME TO ck").expect("no constraint to rename");
    let names = "SELECT string_agg(conname, ' ' ORDER BY conname) FROM pg_constraint WHERE conrelid = 't'::regclass";
    assert_eq!(text_value(&mut c, names).as_deref(), Some("ck nn pk uq x"));
}

/// Renaming a constraint, or the index of one, refuses the name of a constraint trigger of the table
/// and, when it has an index, that of a relation (#942).
#[test]
fn a_renamed_constraint_takes_no_name_of_a_constraint_trigger_or_relation() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
         CREATE TABLE o (a int);
         CREATE TYPE ty AS (a int);
         CREATE TABLE t (a int, n int CONSTRAINT nn NOT NULL, u int CONSTRAINT uq UNIQUE, CONSTRAINT ck CHECK (a > 0),
             CONSTRAINT pk PRIMARY KEY (n));
         CREATE CONSTRAINT TRIGGER ct AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
         CREATE TRIGGER plain AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
    )
    .expect("setup");
    for sql in [
        "ALTER INDEX uq RENAME TO ct",
        "ALTER TABLE t RENAME CONSTRAINT uq TO ct",
        "ALTER TABLE t RENAME CONSTRAINT ck TO ct",
        "ALTER TABLE t RENAME CONSTRAINT nn TO ct",
    ] {
        let e = c.batch_execute(sql).expect_err(sql);
        assert_eq!(message(&e), "constraint \"ct\" for relation \"t\" already exists", "{sql}");
        expect_code(Err::<(), _>(e), "42710");
    }
    for name in ["o", "ty", "t", "pk", "uq"] {
        for sql in [format!("ALTER TABLE t RENAME CONSTRAINT uq TO {name}"), format!("ALTER INDEX uq RENAME TO {name}")] {
            let e = c.batch_execute(&sql).expect_err(&sql);
            assert_eq!(message(&e), format!("relation \"{name}\" already exists"), "{sql}");
            expect_code(Err::<(), _>(e), "42P07");
        }
    }
    c.batch_execute("ALTER TABLE t RENAME CONSTRAINT ck TO o").expect("a check has no index");
    c.batch_execute("ALTER TABLE t RENAME CONSTRAINT uq TO plain").expect("a plain trigger has no constraint");
    let names = "SELECT string_agg(conname, ' ' ORDER BY conname) FROM pg_constraint WHERE conrelid = 't'::regclass";
    assert_eq!(text_value(&mut c, names).as_deref(), Some("ct nn o pk plain"));
}

/// ADD CONSTRAINT refuses the name of a constraint trigger's constraint, which RENAME CONSTRAINT
/// renames without the trigger; a partition added later names its own after the trigger (#971).
#[test]
fn a_constraint_triggers_constraint_is_found_by_name() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
         CREATE TABLE o (a int PRIMARY KEY);
         CREATE TABLE t (a int, b int) PARTITION BY LIST (a);
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1);
         CREATE CONSTRAINT TRIGGER ct AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
    )
    .expect("setup");
    let refused = |c: &mut Client, sql: &str, table: &str| {
        let e = c.batch_execute(sql).expect_err(sql);
        assert_eq!(message(&e), format!("constraint \"ct\" for relation \"{table}\" already exists"), "{sql}");
        expect_code(Err::<(), _>(e), "42710");
    };
    for what in ["CHECK (a > 0)", "UNIQUE (a)", "PRIMARY KEY (a)", "FOREIGN KEY (a) REFERENCES o", "NOT NULL b"] {
        refused(&mut c, &format!("ALTER TABLE t ADD CONSTRAINT ct {what}"), "t");
    }
    refused(&mut c, "ALTER TABLE t ADD COLUMN c int CONSTRAINT ct NOT NULL", "t");
    c.batch_execute("ALTER TABLE t RENAME CONSTRAINT ct TO x").expect("rename");
    refused(&mut c, "ALTER TABLE t ADD CONSTRAINT ct CHECK (a > 0)", "t1");
    c.batch_execute("CREATE TABLE t2 PARTITION OF t FOR VALUES IN (2)").expect("partition");
    let names = "SELECT string_agg(conrelid::regclass || ' ' || tgname || ' ' || conname, ', ' ORDER BY conrelid::regclass::text)
                 FROM pg_constraint JOIN pg_trigger ON tgconstraint = pg_constraint.oid WHERE contype = 't'";
    assert_eq!(text_value(&mut c, names).as_deref(), Some("t ct x, t1 ct ct, t2 ct ct"));
}

/// A composite type's name is taken for an index, and for a relation that is renamed (#971).
#[test]
fn a_composite_types_name_is_a_relations() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE ty AS (a int);
         CREATE SEQUENCE s;
         CREATE VIEW v AS SELECT 1 AS a;
         CREATE MATERIALIZED VIEW mv AS SELECT 1 AS a;
         CREATE TABLE t (a int);
         CREATE UNIQUE INDEX ui ON t (a)",
    )
    .expect("setup");
    for sql in [
        "CREATE INDEX ty ON t (a)",
        "ALTER TABLE t ADD CONSTRAINT ty UNIQUE (a)",
        "ALTER TABLE t ADD CONSTRAINT ty PRIMARY KEY (a)",
        "ALTER TABLE t ADD CONSTRAINT ty EXCLUDE USING btree (a WITH =)",
        "ALTER TABLE t ADD CONSTRAINT ty UNIQUE USING INDEX ui",
        "ALTER SEQUENCE s RENAME TO ty",
        "ALTER TABLE t RENAME TO ty",
        "ALTER VIEW v RENAME TO ty",
        "ALTER MATERIALIZED VIEW mv RENAME TO ty",
    ] {
        let e = c.batch_execute(sql).expect_err(sql);
        assert_eq!(message(&e), "relation \"ty\" already exists", "{sql}");
        expect_code(Err::<(), _>(e), "42P07");
    }
    c.batch_execute("CREATE INDEX IF NOT EXISTS ty ON t (a)").expect("skipped");
    c.batch_execute("CREATE TYPE t_a_idx AS (a int); CREATE INDEX ON t (a)").expect("a name of its own");
    let names = "SELECT string_agg(indexrelid::regclass::text, ' ' ORDER BY indexrelid::regclass::text) FROM pg_index WHERE indrelid = 't'::regclass";
    assert_eq!(text_value(&mut c, names).as_deref(), Some("t_a_idx1 ui"));
}

/// A referential action's rows are checked against deferrable constraints at the end of the statement,
/// or when deferred constraints are (#904).
#[test]
fn a_referential_action_checks_deferrable_constraints() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (0), (1), (2);
         CREATE TABLE x (a int REFERENCES p ON DELETE SET NULL, r int4range,
             CONSTRAINT x_r EXCLUDE USING gist (r WITH &&) WHERE (a IS NULL) DEFERRABLE);
         INSERT INTO x VALUES (1, '[1,5)'), (2, '[3,9)')",
    )
    .expect("setup");
    let detail = |e: &postgres::Error| e.as_db_error().and_then(|e| e.detail()).map(str::to_owned);
    // The row changed last is the one refused.
    let refused = "Key (r)=([3,9)) conflicts with existing key (r)=([1,5)).";
    let e = expect_code(c.batch_execute("DELETE FROM p WHERE id > 0"), "23P01");
    assert_eq!(detail(&e).as_deref(), Some(refused));
    c.batch_execute("BEGIN; SET CONSTRAINTS x_r DEFERRED; DELETE FROM p WHERE id > 0").expect("deferred");
    let e = expect_code(c.batch_execute("COMMIT"), "23P01");
    assert_eq!(detail(&e).as_deref(), Some(refused));
    c.batch_execute(
        "BEGIN; SET CONSTRAINTS x_r DEFERRED; DELETE FROM p WHERE id > 0;
         UPDATE x SET r = '[5,9)' WHERE r = '[3,9)'; COMMIT",
    )
    .expect("the conflict is gone at COMMIT");

    // A unique constraint fails the statement, not the COMMIT.
    c.batch_execute(
        "INSERT INTO p VALUES (1), (2);
         CREATE TABLE u (a int DEFAULT 0 CONSTRAINT u_a UNIQUE DEFERRABLE REFERENCES p ON DELETE SET DEFAULT);
         INSERT INTO u VALUES (1), (2)",
    )
    .expect("unique");
    c.batch_execute("BEGIN").expect("BEGIN");
    expect_code(c.batch_execute("DELETE FROM p WHERE id > 0"), "23505");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");

    // So does a row that meets one whose key the action keeps.
    c.batch_execute(
        "CREATE TABLE k (a int REFERENCES p ON DELETE SET NULL, b int REFERENCES p ON DELETE SET NULL,
             CONSTRAINT k_a EXCLUDE USING btree ((coalesce(a, 9)) WITH =) DEFERRABLE);
         DELETE FROM u; INSERT INTO k VALUES (1, NULL), (NULL, 2)",
    )
    .expect("kept");
    expect_code(c.batch_execute("DELETE FROM p WHERE id > 0"), "23P01");
}

/// A conflict that another part of the statement ends is none (#904).
#[test]
fn a_referential_action_checks_deferrable_constraints_after_the_whole_statement() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY) PARTITION BY RANGE (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
         CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20);
         CREATE TABLE t (n int, a int REFERENCES p ON DELETE SET NULL, b int REFERENCES p ON DELETE CASCADE, k int,
             CONSTRAINT x EXCLUDE USING btree (k WITH =) WHERE (a IS NULL) DEFERRABLE);
         INSERT INTO p VALUES (1), (11); INSERT INTO t VALUES (1, 1, NULL, 1), (2, NULL, 11, 1)",
    )
    .expect("setup");
    let left = "SELECT string_agg(n::text, ',') FROM t";
    c.batch_execute("DELETE FROM p").expect("the other partition's action deletes the row");
    assert_eq!(text_value(&mut c, left).as_deref(), Some("1"));
    c.batch_execute("TRUNCATE t; INSERT INTO p VALUES (1); INSERT INTO t VALUES (1, 1, NULL, 1), (2, NULL, NULL, 1)").expect("rows");
    c.batch_execute("WITH d AS (DELETE FROM p) DELETE FROM t WHERE n = 2").expect("the outer DELETE deletes the row");
    assert_eq!(text_value(&mut c, left).as_deref(), Some("1"));
}
