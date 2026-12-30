//! Trigger catalog metadata, with the examples of the issues that reported them: transition
//! tables (`REFERENCING`), constraint triggers (`CONSTRAINT` / `FROM` / `DEFERRABLE` /
//! `INITIALLY`) and what a WHEN condition depends on. Every expectation holds on PostgreSQL 18
//! (run with `PGMEM_TEST_DSN`); the wider matrix is `conformance/ddl/trigger_metadata.slt`.

use crate::support::{expect_code, setup, text_value, texts};

fn rows(c: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

const FN: &str = "CREATE FUNCTION public.trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";

#[test]
fn transition_tables_are_stored_and_printed() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE public.t (id int)").expect("statement runs");
    c.batch_execute(FN).expect("statement runs");
    c.batch_execute(
        "CREATE TRIGGER trg_after AFTER DELETE ON public.t REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION public.trg();
         CREATE TRIGGER trg_ins AFTER INSERT ON public.t REFERENCING NEW TABLE new_rows FOR EACH STATEMENT EXECUTE FUNCTION public.trg();
         CREATE TRIGGER trg_upd AFTER UPDATE ON public.t REFERENCING NEW TABLE AS n OLD TABLE AS o FOR EACH ROW EXECUTE FUNCTION public.trg()",
    )
    .expect("statement runs");
    assert_eq!(
        rows(&mut c, "SELECT pg_get_triggerdef(oid, true), tgoldtable, tgnewtable FROM pg_trigger WHERE tgname = 'trg_after'"),
        vec![vec![
            "CREATE TRIGGER trg_after AFTER DELETE ON t REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION trg()",
            "old_rows",
            "NULL"
        ]]
    );
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'trg_ins'").as_deref(),
        Some("CREATE TRIGGER trg_ins AFTER INSERT ON public.t REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION trg()")
    );
    // OLD is printed before NEW whatever the order written.
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_triggerdef(oid, true) FROM pg_trigger WHERE tgname = 'trg_upd'").as_deref(),
        Some("CREATE TRIGGER trg_upd AFTER UPDATE ON t REFERENCING OLD TABLE AS o NEW TABLE AS n FOR EACH ROW EXECUTE FUNCTION trg()")
    );
}

#[test]
fn transition_table_restrictions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int)").expect("statement runs");
    c.batch_execute(FN).expect("statement runs");
    let create = |c: &mut postgres::Client, timing: &str, event: &str, refs: &str| {
        c.batch_execute(&format!("CREATE TRIGGER x {timing} {event} ON t REFERENCING {refs} FOR EACH STATEMENT EXECUTE FUNCTION trg()"))
    };
    expect_code(create(&mut c, "BEFORE", "INSERT", "NEW TABLE AS n"), "42P17");
    expect_code(create(&mut c, "AFTER", "INSERT", "OLD TABLE AS n"), "42P17");
    expect_code(create(&mut c, "AFTER", "DELETE", "NEW TABLE AS n"), "42P17");
    expect_code(create(&mut c, "AFTER", "UPDATE", "OLD TABLE AS n NEW TABLE AS n"), "42P17");
    expect_code(create(&mut c, "AFTER", "INSERT", "NEW TABLE AS a NEW TABLE AS b"), "42P17");
    expect_code(create(&mut c, "AFTER", "INSERT OR UPDATE", "NEW TABLE AS n"), "0A000");
    expect_code(create(&mut c, "AFTER", "UPDATE OF id", "NEW TABLE AS n"), "0A000");
    expect_code(create(&mut c, "AFTER", "TRUNCATE", "NEW TABLE AS n"), "0A000");
    expect_code(create(&mut c, "AFTER", "INSERT", "NEW ROW AS n"), "0A000");
}

#[test]
fn constraint_trigger_metadata() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE public.t (id int); CREATE TABLE public.ref (id int primary key)").expect("statement runs");
    c.batch_execute(FN).expect("statement runs");
    c.batch_execute(
        "CREATE CONSTRAINT TRIGGER trg_const AFTER INSERT ON public.t FROM public.ref DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.trg();
         CREATE CONSTRAINT TRIGGER trg_plain AFTER INSERT ON public.t FOR EACH ROW EXECUTE FUNCTION public.trg();
         CREATE CONSTRAINT TRIGGER trg_init AFTER INSERT ON public.t INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.trg()",
    )
    .expect("statement runs");
    assert_eq!(
        rows(
            &mut c,
            "SELECT pg_get_triggerdef(oid, true), tgconstraint <> 0, tgconstrrelid::regclass::text, tgconstrindid, tgdeferrable, tginitdeferred
             FROM pg_trigger WHERE tgname = 'trg_const'"
        ),
        vec![vec![
            "CREATE CONSTRAINT TRIGGER trg_const AFTER INSERT ON t FROM ref DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION trg()",
            "t",
            "ref",
            "0",
            "t",
            "t"
        ]]
    );
    // Without a FROM table tgconstrrelid is 0; without DEFERRABLE the trigger is NOT DEFERRABLE.
    assert_eq!(
        rows(&mut c, "SELECT pg_get_triggerdef(oid, true), tgconstrrelid FROM pg_trigger WHERE tgname = 'trg_plain'"),
        vec![vec![
            "CREATE CONSTRAINT TRIGGER trg_plain AFTER INSERT ON t NOT DEFERRABLE INITIALLY IMMEDIATE FOR EACH ROW EXECUTE FUNCTION trg()",
            "0"
        ]]
    );
    // INITIALLY DEFERRED alone implies DEFERRABLE.
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_triggerdef(oid, true) FROM pg_trigger WHERE tgname = 'trg_init'").as_deref(),
        Some("CREATE CONSTRAINT TRIGGER trg_init AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION trg()")
    );
    // A constraint trigger is a constraint of its table named like the trigger.
    assert_eq!(
        rows(
            &mut c,
            "SELECT c.conname, c.contype, c.conrelid::regclass::text, c.condeferrable, c.condeferred, pg_get_constraintdef(c.oid)
             FROM pg_constraint c JOIN pg_trigger t ON t.tgconstraint = c.oid WHERE t.tgname = 'trg_const'"
        ),
        vec![vec!["trg_const", "t", "t", "t", "t", "TRIGGER DEFERRABLE INITIALLY DEFERRED"]]
    );
    // The constraint and the FROM dependency go with the trigger / the FROM table.
    c.batch_execute("DROP TABLE public.ref").expect("statement runs");
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_trigger WHERE tgname = 'trg_const'").as_deref(), Some("0"));
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_constraint WHERE conname = 'trg_const'").as_deref(), Some("0"));
    c.batch_execute("DROP TRIGGER trg_plain ON t").expect("statement runs");
    assert_eq!(
        text_value(&mut c, "SELECT count(*) FROM pg_constraint WHERE contype = 't' AND conname = 'trg_plain'").as_deref(),
        Some("0")
    );
}

#[test]
fn constraint_trigger_survives_commit_and_rollback() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int)").expect("statement runs");
    c.batch_execute(FN).expect("statement runs");
    c.batch_execute(
        "BEGIN; CREATE CONSTRAINT TRIGGER kept AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION trg(); INSERT INTO t VALUES (1); COMMIT;
         BEGIN; CREATE CONSTRAINT TRIGGER gone AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION trg(); ROLLBACK",
    )
    .expect("statement runs");
    assert_eq!(
        rows(&mut c, "SELECT conname, condeferrable, condeferred FROM pg_constraint WHERE contype = 't' ORDER BY 1"),
        vec![vec!["kept", "t", "t"]]
    );
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_trigger WHERE tgname = 'gone'").as_deref(), Some("0"));
}

#[test]
fn when_condition_dependencies() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE public.t (id int, name text)").expect("statement runs");
    c.batch_execute(FN).expect("statement runs");
    c.batch_execute(
        "CREATE TRIGGER trg_before BEFORE UPDATE OF name ON public.t FOR EACH ROW WHEN (new.id > 0) EXECUTE FUNCTION public.trg()",
    )
    .expect("statement runs");
    let deps = "SELECT d.refobjid::regclass::text, d.refobjsubid, a.attname
        FROM pg_trigger t
        JOIN pg_depend d ON d.classid = 'pg_trigger'::regclass AND d.objid = t.oid
        LEFT JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
        WHERE d.refclassid = 'pg_class'::regclass AND t.tgname = 'trg_before'
        ORDER BY 2";
    assert_eq!(rows(&mut c, deps), vec![vec!["t", "0", "NULL"], vec!["t", "1", "id"], vec!["t", "2", "name"]]);
    // The trigger blocks what the dependency says it blocks.
    expect_code(c.batch_execute("ALTER TABLE t DROP COLUMN id"), "2BP01");
    expect_code(c.batch_execute("ALTER TABLE t DROP COLUMN name"), "2BP01");
    expect_code(c.batch_execute("ALTER TABLE t ALTER COLUMN id TYPE bigint"), "0A000");
    // A rename follows the trigger (it depends on the column, not its name).
    c.batch_execute("ALTER TABLE t RENAME COLUMN name TO label; ALTER TABLE t RENAME COLUMN id TO ident").expect("statement runs");
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_triggerdef(oid, true) FROM pg_trigger WHERE tgname = 'trg_before'").as_deref(),
        Some("CREATE TRIGGER trg_before BEFORE UPDATE OF label ON t FOR EACH ROW WHEN (new.ident > 0) EXECUTE FUNCTION trg()")
    );
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'trg_before'").as_deref(),
        Some("CREATE TRIGGER trg_before BEFORE UPDATE OF label ON public.t FOR EACH ROW WHEN ((new.ident > 0)) EXECUTE FUNCTION trg()")
    );
    c.batch_execute("ALTER TABLE t DROP COLUMN ident CASCADE").expect("statement runs");
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_trigger WHERE tgname = 'trg_before'").as_deref(), Some("0"));
}
