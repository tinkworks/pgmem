//! Table inheritance: CREATE TABLE ... INHERITS (column merging, inherited CHECK / NOT NULL
//! constraints and defaults), scans and UPDATE / DELETE of a parent with and without ONLY,
//! ALTER TABLE recursion and its errors, ALTER TABLE ... [NO] INHERIT, the catalogs
//! (pg_inherits, attinhcount / attislocal, coninhcount / conislocal / connoinherit,
//! relhassubclass) and DROP TABLE.

use crate::support::{RawConn, TestDb, expect_code, message, setup, texts};

fn rows(c: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

/// The NOTICE messages of one simple query (which must succeed).
fn notices(db: &TestDb, c: &mut postgres::Client, sql: &str) -> Vec<String> {
    let mut raw = RawConn::connect(db, c);
    let r = raw.query(sql);
    assert!(r.errors.is_empty(), "{sql}: {:?}", r.errors);
    r.notices
}

const ATTS: &str = "SELECT attrelid::regclass::text, attname::text, attnum::text, attnotnull::text, attislocal::text, attinhcount::text
    FROM pg_attribute WHERE attrelid IN ('p'::regclass, 'q'::regclass, 'c'::regclass, 'm'::regclass) AND attnum > 0 AND NOT attisdropped
    ORDER BY 1, attnum";

const CONS: &str = "SELECT conrelid::regclass::text, conname::text, contype::text, conislocal::text, coninhcount::text, connoinherit::text
    FROM pg_constraint WHERE conrelid IN (SELECT oid FROM pg_class WHERE relnamespace = 'public'::regnamespace) ORDER BY 1, 2";

#[test]
fn create_inherits_merges_columns() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int NOT NULL, b text DEFAULT 'pb', CONSTRAINT pc CHECK (a > 0), CONSTRAINT pn CHECK (a < 1000) NO INHERIT);
         CREATE TABLE q (a int, d int NOT NULL)",
    )
    .expect("parents");
    assert_eq!(
        notices(&db, &mut c, "CREATE TABLE c (b text, c int, a int) INHERITS (p)"),
        [
            "moving and merging column \"b\" with inherited definition\nUser-specified column moved to the position of the inherited column.",
            "moving and merging column \"a\" with inherited definition\nUser-specified column moved to the position of the inherited column."
        ]
    );
    assert_eq!(notices(&db, &mut c, "CREATE TABLE m (e int) INHERITS (p, q)"), ["merging multiple inherited definitions of column \"a\""]);
    assert_eq!(
        rows(&mut c, ATTS),
        [
            ["c", "a", "1", "true", "true", "1"],
            ["c", "b", "2", "false", "true", "1"],
            ["c", "c", "3", "false", "true", "0"],
            ["m", "a", "1", "true", "false", "2"],
            ["m", "b", "2", "false", "false", "1"],
            ["m", "d", "3", "true", "false", "1"],
            ["m", "e", "4", "false", "true", "0"],
            ["p", "a", "1", "true", "true", "0"],
            ["p", "b", "2", "false", "true", "0"],
            ["q", "a", "1", "false", "true", "0"],
            ["q", "d", "2", "true", "true", "0"],
        ]
    );
    assert_eq!(
        rows(&mut c, CONS),
        [
            ["c", "p_a_not_null", "n", "false", "1", "false"],
            ["c", "pc", "c", "false", "1", "false"],
            ["m", "p_a_not_null", "n", "false", "1", "false"],
            ["m", "pc", "c", "false", "1", "false"],
            ["m", "q_d_not_null", "n", "false", "1", "false"],
            ["p", "p_a_not_null", "n", "true", "0", "false"],
            ["p", "pc", "c", "true", "0", "false"],
            ["p", "pn", "c", "true", "0", "true"],
            ["q", "q_d_not_null", "n", "true", "0", "false"],
        ]
    );
    // Defaults and constraints are inherited (NO INHERIT ones are not).
    c.batch_execute("INSERT INTO m (a, d) VALUES (5000, 1)").expect("NO INHERIT check stays on the parent");
    assert_eq!(rows(&mut c, "SELECT b FROM m"), [["pb"]]);
    let e = expect_code(c.batch_execute("INSERT INTO c (a) VALUES (0)"), "23514");
    assert_eq!(message(&e), "new row for relation \"c\" violates check constraint \"pc\"");
    expect_code(c.batch_execute("INSERT INTO c (b) VALUES ('x')"), "23502");
    assert_eq!(
        rows(&mut c, "SELECT inhrelid::regclass::text, inhparent::regclass::text, inhseqno::text FROM pg_inherits ORDER BY 1, 3"),
        [["c", "p", "1"], ["m", "p", "1"], ["m", "q", "2"]]
    );
    assert_eq!(
        rows(&mut c, "SELECT relname::text, relhassubclass::text FROM pg_class WHERE relname IN ('p', 'q', 'c', 'm') ORDER BY relname"),
        [["c", "false"], ["m", "false"], ["p", "true"], ["q", "true"]]
    );
    // A local CHECK with the inherited name and expression merges into it.
    assert_eq!(
        notices(&db, &mut c, "CREATE TABLE c2 (a int, CONSTRAINT pc CHECK (a > 0)) INHERITS (p)"),
        ["merging column \"a\" with inherited definition", "merging constraint \"pc\" with inherited definition"]
    );
    assert_eq!(
        rows(&mut c, "SELECT conislocal::text, coninhcount::text FROM pg_constraint WHERE conrelid = 'c2'::regclass AND conname = 'pc'"),
        [["true", "1"]]
    );
}

#[test]
fn create_inherits_errors() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int NOT NULL, b text DEFAULT 'pb', CONSTRAINT ck CHECK (a > 0));
         CREATE TABLE q (b text DEFAULT 'qb');
         CREATE TABLE r (a bigint);
         CREATE VIEW v AS SELECT 1 AS x;
         CREATE TABLE pt (a int) PARTITION BY LIST (a)",
    )
    .expect("schema");
    let e = expect_code(c.batch_execute("CREATE TABLE c (a bigint) INHERITS (p)"), "42804");
    assert_eq!(message(&e), "column \"a\" has a type conflict");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("integer versus bigint"));
    let e = expect_code(c.batch_execute("CREATE TABLE c () INHERITS (p, r)"), "42804");
    assert_eq!(message(&e), "inherited column \"a\" has a type conflict");
    let e = expect_code(c.batch_execute("CREATE TABLE c (b text COLLATE \"C\") INHERITS (p)"), "42P21");
    assert_eq!(message(&e), "column \"b\" has a collation conflict");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("\"default\" versus \"C\""));
    let e = expect_code(c.batch_execute("CREATE TABLE c () INHERITS (p, q)"), "42611");
    assert_eq!(message(&e), "column \"b\" inherits conflicting default values");
    c.batch_execute("CREATE TABLE c_ok (b text DEFAULT 'own') INHERITS (p, q)").expect("an explicit default resolves the conflict");
    let e = expect_code(c.batch_execute("CREATE TABLE c () INHERITS (p, p)"), "42P07");
    assert_eq!(message(&e), "relation \"p\" would be inherited from more than once");
    let e = expect_code(c.batch_execute("CREATE TABLE c () INHERITS (nope)"), "42P01");
    assert_eq!(message(&e), "relation \"nope\" does not exist");
    let e = expect_code(c.batch_execute("CREATE TABLE c () INHERITS (v)"), "42809");
    assert_eq!(message(&e), "inherited relation \"v\" is not a table or foreign table");
    let e = expect_code(c.batch_execute("CREATE TABLE c () INHERITS (pt)"), "42809");
    assert_eq!(message(&e), "cannot inherit from partitioned table \"pt\"");
    let e = expect_code(c.batch_execute("CREATE TABLE c (CONSTRAINT ck CHECK (a > 1)) INHERITS (p)"), "42710");
    assert_eq!(message(&e), "constraint \"ck\" for relation \"c\" already exists");
}

#[test]
fn scans_and_dml_recurse_unless_only() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int, v text);
         CREATE TABLE c (extra int DEFAULT 9) INHERITS (p);
         CREATE TABLE g (v2 int) INHERITS (c);
         CREATE UNIQUE INDEX p_id ON p (id);
         INSERT INTO p VALUES (1, 'p');
         INSERT INTO c VALUES (1, 'c');
         INSERT INTO g VALUES (3, 'g', 0, 7)",
    )
    .expect("schema");
    let all = "SELECT tableoid::regclass::text, id::text, v FROM p ORDER BY id, v";
    assert_eq!(rows(&mut c, all), [["c", "1", "c"], ["p", "1", "p"], ["g", "3", "g"]]);
    assert_eq!(rows(&mut c, "SELECT * FROM p* ORDER BY id, v"), [["1", "c"], ["1", "p"], ["3", "g"]]);
    assert_eq!(rows(&mut c, "SELECT id::text, v FROM ONLY p"), [["1", "p"]]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM c"), [["2"]]);
    // INSERT goes only to the named table; the parent's unique index does not cover children.
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM ONLY c"), [["1"]]);
    let mut updated = rows(&mut c, "UPDATE p SET v = v || '!' WHERE id = 1 RETURNING tableoid::regclass::text, *");
    updated.sort();
    assert_eq!(updated, [["c", "1", "c!"], ["p", "1", "p!"]]);
    assert_eq!(rows(&mut c, "UPDATE ONLY p SET v = 'only' RETURNING v"), [["only"]]);
    assert_eq!(rows(&mut c, all), [["c", "1", "c!"], ["p", "1", "only"], ["g", "3", "g"]]);
    assert_eq!(rows(&mut c, "SELECT v, extra::text FROM c ORDER BY id"), [["c!", "9"], ["g", "0"]]);
    assert_eq!(rows(&mut c, "DELETE FROM ONLY p RETURNING id::text"), [["1"]]);
    assert_eq!(rows(&mut c, "DELETE FROM p WHERE v = 'g' RETURNING tableoid::regclass::text"), [["g"]]);
    assert_eq!(rows(&mut c, all), [["c", "1", "c!"]]);
    c.batch_execute("TRUNCATE ONLY p").expect("truncate only");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM p"), [["1"]]);
    c.batch_execute("TRUNCATE p").expect("truncate");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM p"), [["0"]]);
}

#[test]
fn triggers_fire_per_table() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int);
         CREATE TABLE c () INHERITS (p);
         CREATE TABLE log (what text);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN INSERT INTO log VALUES (TG_TABLE_NAME || ' ' || TG_LEVEL || ' ' || TG_OP); RETURN NULL; END $$;
         CREATE TRIGGER p_row AFTER UPDATE ON p FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER p_stmt AFTER UPDATE ON p FOR EACH STATEMENT EXECUTE FUNCTION note();
         CREATE TRIGGER c_row AFTER UPDATE ON c FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER c_stmt AFTER UPDATE ON c FOR EACH STATEMENT EXECUTE FUNCTION note();
         INSERT INTO p VALUES (1); INSERT INTO c VALUES (2);
         UPDATE p SET id = id + 10",
    )
    .expect("schema");
    let mut log = rows(&mut c, "SELECT what FROM log");
    log.sort();
    assert_eq!(log, [["c ROW UPDATE"], ["p ROW UPDATE"], ["p STATEMENT UPDATE"]]);
}

#[test]
fn alter_table_recurses() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int NOT NULL, b text);
         CREATE TABLE c (x int) INHERITS (p);
         CREATE TABLE g () INHERITS (c);
         INSERT INTO c VALUES (1, 'one', 2)",
    )
    .expect("schema");
    c.batch_execute("ALTER TABLE p ADD COLUMN d int DEFAULT 5").expect("add column");
    assert_eq!(rows(&mut c, "SELECT d::text FROM c"), [["5"]]);
    c.batch_execute("ALTER TABLE c ADD COLUMN e int").expect("add to child");
    assert_eq!(notices(&db, &mut c, "ALTER TABLE p ADD COLUMN e int"), ["merging definition of column \"e\" for child \"c\""]);
    let atts = "SELECT attrelid::regclass::text || '.' || attname || ' ' || attislocal || ' ' || attinhcount FROM pg_attribute
        WHERE attrelid IN ('c'::regclass, 'g'::regclass) AND attnum > 0 AND NOT attisdropped ORDER BY attrelid::regclass::text, attnum";
    assert_eq!(
        rows(&mut c, atts).concat(),
        [
            "c.a false 1",
            "c.b false 1",
            "c.x true 0",
            "c.d false 1",
            "c.e true 1",
            "g.a false 1",
            "g.b false 1",
            "g.x false 1",
            "g.d false 1",
            "g.e false 1"
        ]
    );
    let e = expect_code(c.batch_execute("ALTER TABLE c DROP COLUMN a"), "42P16");
    assert_eq!(message(&e), "cannot drop inherited column \"a\"");
    let e = expect_code(c.batch_execute("ALTER TABLE c RENAME COLUMN a TO z"), "42P16");
    assert_eq!(message(&e), "cannot rename inherited column \"a\"");
    let e = expect_code(c.batch_execute("ALTER TABLE c ALTER COLUMN a TYPE bigint"), "42P16");
    assert_eq!(message(&e), "cannot alter inherited column \"a\"");
    let e = expect_code(c.batch_execute("ALTER TABLE c ALTER COLUMN a DROP NOT NULL"), "42P16");
    assert_eq!(message(&e), "cannot drop inherited constraint \"p_a_not_null\" of relation \"c\"");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY p ADD COLUMN z int"), "42P16");
    assert_eq!(message(&e), "column must be added to child tables too");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY p RENAME COLUMN b TO bb"), "42P16");
    assert_eq!(message(&e), "inherited column \"b\" must be renamed in child tables too");
    c.batch_execute("ALTER TABLE p RENAME COLUMN b TO bb").expect("rename recurses");
    assert_eq!(rows(&mut c, "SELECT bb FROM g UNION ALL SELECT bb FROM c"), [["one"]]);
    c.batch_execute("ALTER TABLE ONLY p DROP COLUMN d").expect("drop only");
    c.batch_execute("ALTER TABLE p DROP COLUMN e").expect("drop recurses");
    assert_eq!(
        rows(&mut c, atts).concat(),
        [
            "c.a false 1",
            "c.bb false 1",
            "c.x true 0",
            "c.d true 0",
            "c.e true 0",
            "g.a false 1",
            "g.bb false 1",
            "g.x false 1",
            "g.d false 1",
            "g.e false 1"
        ]
    );
    c.batch_execute("ALTER TABLE p ALTER COLUMN bb SET DEFAULT 'dflt'; INSERT INTO g (a) VALUES (7)").expect("set default recurses");
    assert_eq!(rows(&mut c, "SELECT bb FROM g"), [["dflt"]]);
    c.batch_execute("ALTER TABLE p ALTER COLUMN a TYPE bigint").expect("type recurses");
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, atttypid::regtype::text FROM pg_attribute WHERE attname = 'a' AND attrelid IN ('p'::regclass, 'g'::regclass) ORDER BY 1"
        ),
        [["g", "bigint"], ["p", "bigint"]]
    );
}

#[test]
fn constraints_recurse() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int NOT NULL, b text);
         CREATE TABLE c () INHERITS (p);
         CREATE TABLE g () INHERITS (c)",
    )
    .expect("schema");
    c.batch_execute("ALTER TABLE p ADD CONSTRAINT ck CHECK (a > 0)").expect("add check");
    let e = expect_code(c.batch_execute("INSERT INTO g VALUES (0)"), "23514");
    assert_eq!(message(&e), "new row for relation \"g\" violates check constraint \"ck\"");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY p ADD CONSTRAINT ck2 CHECK (a > 0)"), "42P16");
    assert_eq!(message(&e), "constraint must be added to child tables too");
    c.batch_execute("ALTER TABLE ONLY p ADD CONSTRAINT ck3 CHECK (a > 1) NO INHERIT").expect("no inherit");
    c.batch_execute("ALTER TABLE p ALTER COLUMN b SET NOT NULL").expect("set not null recurses");
    let e = expect_code(c.batch_execute("ALTER TABLE c DROP CONSTRAINT ck"), "42P16");
    assert_eq!(message(&e), "cannot drop inherited constraint \"ck\" of relation \"c\"");
    let e = expect_code(c.batch_execute("ALTER TABLE c RENAME CONSTRAINT ck TO ck9"), "42P16");
    assert_eq!(message(&e), "cannot rename inherited constraint \"ck\"");
    let e = expect_code(c.batch_execute("ALTER TABLE c ALTER COLUMN b DROP NOT NULL"), "42P16");
    assert_eq!(message(&e), "cannot drop inherited constraint \"p_b_not_null\" of relation \"c\"");
    assert_eq!(
        rows(&mut c, CONS),
        [
            ["c", "ck", "c", "false", "1", "false"],
            ["c", "p_a_not_null", "n", "false", "1", "false"],
            ["c", "p_b_not_null", "n", "false", "1", "false"],
            ["g", "ck", "c", "false", "1", "false"],
            ["g", "p_a_not_null", "n", "false", "1", "false"],
            ["g", "p_b_not_null", "n", "false", "1", "false"],
            ["p", "ck", "c", "true", "0", "false"],
            ["p", "ck3", "c", "true", "0", "true"],
            ["p", "p_a_not_null", "n", "true", "0", "false"],
            ["p", "p_b_not_null", "n", "true", "0", "false"],
        ]
    );
    c.batch_execute("ALTER TABLE p RENAME CONSTRAINT ck TO ckr").expect("rename recurses");
    c.batch_execute("ALTER TABLE p DROP CONSTRAINT ckr").expect("drop recurses");
    c.batch_execute("ALTER TABLE ONLY p ALTER COLUMN a DROP NOT NULL").expect("drop not null only");
    assert_eq!(
        rows(&mut c, CONS),
        [
            ["c", "p_a_not_null", "n", "true", "0", "false"],
            ["c", "p_b_not_null", "n", "false", "1", "false"],
            ["g", "p_a_not_null", "n", "false", "1", "false"],
            ["g", "p_b_not_null", "n", "false", "1", "false"],
            ["p", "ck3", "c", "true", "0", "true"],
            ["p", "p_b_not_null", "n", "true", "0", "false"],
        ]
    );
    c.batch_execute("ALTER TABLE c ADD CONSTRAINT m CHECK (a <> 5)").expect("child check");
    assert_eq!(
        notices(&db, &mut c, "ALTER TABLE p ADD CONSTRAINT m CHECK (a <> 5)"),
        ["merging constraint \"m\" with inherited definition"]
    );
    c.batch_execute("ALTER TABLE g ADD CONSTRAINT g_ck CHECK (a > 100)").expect("grandchild check");
    let e = expect_code(c.batch_execute("ALTER TABLE p ADD CONSTRAINT g_ck CHECK (a > 0)"), "42710");
    assert_eq!(message(&e), "constraint \"g_ck\" for relation \"g\" already exists");
}

/// `ONLY ... VALIDATE CONSTRAINT` is allowed when no inherited copy exists (NO INHERIT checks,
/// foreign keys), rejected only for an unvalidated inherited check, and a no-op once validated.
#[test]
fn only_validate_constraint_matches_inherited_copies() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE ref (id int PRIMARY KEY);
         CREATE TABLE p (x int, rid int);
         ALTER TABLE p ADD CONSTRAINT p_rid_fkey FOREIGN KEY (rid) REFERENCES ref(id) NOT VALID;
         CREATE TABLE c () INHERITS (p);
         ALTER TABLE ONLY p VALIDATE CONSTRAINT p_rid_fkey;
         CREATE TABLE q (x int);
         CREATE TABLE qc () INHERITS (q);
         ALTER TABLE q ADD CONSTRAINT q_nv CHECK (x > 0) NO INHERIT NOT VALID;
         ALTER TABLE ONLY q VALIDATE CONSTRAINT q_nv;
         ALTER TABLE p ADD CONSTRAINT p2_rid_fkey FOREIGN KEY (rid) REFERENCES ref(id) NOT VALID;
         ALTER TABLE p VALIDATE CONSTRAINT p2_rid_fkey;
         ALTER TABLE q ADD CONSTRAINT q_nv2 CHECK (x > 0) NO INHERIT NOT VALID;
         ALTER TABLE q VALIDATE CONSTRAINT q_nv2",
    )
    .expect("only validate non-inherited constraints");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname, convalidated::text FROM pg_constraint
               WHERE conname IN ('p_rid_fkey', 'p2_rid_fkey', 'q_nv', 'q_nv2') ORDER BY 1, 2"
        ),
        [["p", "p2_rid_fkey", "true"], ["p", "p_rid_fkey", "true"], ["q", "q_nv", "true"], ["q", "q_nv2", "true"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT count(*)::text FROM pg_constraint
               WHERE conrelid IN ('c'::regclass, 'qc'::regclass) AND conname IN ('p_rid_fkey', 'p2_rid_fkey', 'q_nv', 'q_nv2')"
        ),
        [["0"]]
    );
    c.batch_execute(
        "CREATE TABLE ih (x int);
         CREATE TABLE ihc () INHERITS (ih);
         ALTER TABLE ih ADD CONSTRAINT ih_ck CHECK (x > 0) NOT VALID",
    )
    .expect("inherited check schema");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY ih VALIDATE CONSTRAINT ih_ck"), "42P16");
    assert_eq!(message(&e), "constraint must be validated on child tables too");
    c.batch_execute("ALTER TABLE ih VALIDATE CONSTRAINT ih_ck; ALTER TABLE ONLY ih VALIDATE CONSTRAINT ih_ck")
        .expect("only validate a validated check");
}

#[test]
fn alter_inherit_and_no_inherit() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int NOT NULL, b text, CONSTRAINT ck CHECK (a > 0));
         CREATE TABLE c () INHERITS (p);
         CREATE TABLE z1 (q int);
         CREATE TABLE z2 (a text, b text);
         CREATE TABLE z3 (a int, b text);
         CREATE TABLE z4 (a int NOT NULL, b text);
         CREATE TABLE z5 (a int NOT NULL, b text, CONSTRAINT ck CHECK (a > 0), extra int);
         INSERT INTO z5 VALUES (4, 'z5', 0)",
    )
    .expect("schema");
    let e = expect_code(c.batch_execute("ALTER TABLE p INHERIT c"), "42P07");
    assert_eq!(message(&e), "circular inheritance not allowed");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("\"c\" is already a child of \"p\"."));
    let e = expect_code(c.batch_execute("ALTER TABLE c INHERIT p"), "42P07");
    assert_eq!(message(&e), "relation \"p\" would be inherited from more than once");
    let e = expect_code(c.batch_execute("ALTER TABLE z1 INHERIT p"), "42804");
    assert_eq!(message(&e), "child table is missing column \"a\"");
    let e = expect_code(c.batch_execute("ALTER TABLE z2 INHERIT p"), "42804");
    assert_eq!(message(&e), "child table \"z2\" has different type for column \"a\"");
    let e = expect_code(c.batch_execute("ALTER TABLE z3 INHERIT p"), "42804");
    assert_eq!(message(&e), "column \"a\" in child table \"z3\" must be marked NOT NULL");
    let e = expect_code(c.batch_execute("ALTER TABLE z4 INHERIT p"), "42804");
    assert_eq!(message(&e), "child table is missing constraint \"ck\"");
    c.batch_execute("ALTER TABLE z5 INHERIT p").expect("inherit");
    assert_eq!(rows(&mut c, "SELECT tableoid::regclass::text, a::text FROM p"), [["z5", "4"]]);
    let state = "SELECT attname || ' ' || attislocal || ' ' || attinhcount FROM pg_attribute WHERE attrelid = 'z5'::regclass AND attnum > 0 ORDER BY attnum";
    assert_eq!(rows(&mut c, state).concat(), ["a true 1", "b true 1", "extra true 0"]);
    let cons =
        "SELECT conname || ' ' || conislocal || ' ' || coninhcount FROM pg_constraint WHERE conrelid = 'z5'::regclass ORDER BY conname";
    assert_eq!(rows(&mut c, cons).concat(), ["ck true 1", "z5_a_not_null true 1"]);
    let e = expect_code(c.batch_execute("ALTER TABLE z5 DROP COLUMN a"), "42P16");
    assert_eq!(message(&e), "cannot drop inherited column \"a\"");
    c.batch_execute("ALTER TABLE c NO INHERIT p; ALTER TABLE z5 NO INHERIT p").expect("no inherit");
    assert_eq!(rows(&mut c, state).concat(), ["a true 0", "b true 0", "extra true 0"]);
    assert_eq!(rows(&mut c, cons).concat(), ["ck true 0", "z5_a_not_null true 0"]);
    let atts = "SELECT attname || ' ' || attislocal || ' ' || attinhcount FROM pg_attribute WHERE attrelid = 'c'::regclass AND attnum > 0 ORDER BY attnum";
    assert_eq!(rows(&mut c, atts).concat(), ["a true 0", "b true 0"]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM p"), [["0"]]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM pg_inherits"), [["0"]]);
    // relhassubclass stays set until VACUUM, as in Postgres.
    assert_eq!(rows(&mut c, "SELECT relhassubclass::text FROM pg_class WHERE relname = 'p'"), [["true"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE c NO INHERIT p"), "42P01");
    assert_eq!(message(&e), "relation \"p\" is not a parent of relation \"c\"");
}

#[test]
fn drop_parent_needs_cascade() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int);
         CREATE TABLE c () INHERITS (p);
         CREATE TABLE m () INHERITS (p)",
    )
    .expect("schema");
    let e = expect_code(c.batch_execute("DROP TABLE p"), "2BP01");
    assert_eq!(message(&e), "cannot drop table p because other objects depend on it");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("table c depends on table p\ntable m depends on table p"));
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    c.batch_execute("DROP TABLE m").expect("drop child");
    assert_eq!(notices(&db, &mut c, "DROP TABLE p CASCADE"), ["drop cascades to table c"]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM pg_class WHERE relname IN ('p', 'c')"), [["0"]]);
    c.batch_execute("CREATE TABLE p (a int); CREATE TABLE c () INHERITS (p); DROP TABLE p, c").expect("drop both");
}

#[test]
fn view_over_only_parent() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int);
         CREATE TABLE c () INHERITS (p);
         INSERT INTO p VALUES (1); INSERT INTO c VALUES (2);
         CREATE VIEW vo AS SELECT a FROM ONLY p;
         CREATE VIEW va AS SELECT a FROM p",
    )
    .expect("schema");
    assert_eq!(rows(&mut c, "SELECT pg_get_viewdef('vo')"), [[" SELECT a\n   FROM ONLY p;"]]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM vo"), [["1"]]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM va"), [["2"]]);
}

/// This backend's relation locks after `sql` in a fresh transaction, as "relation mode".
fn locks_of(c: &mut postgres::Client, sql: &str) -> Vec<String> {
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let out = texts(
        c,
        "SELECT l FROM (SELECT relation::regclass::text || ' ' || mode AS l FROM pg_locks \
         WHERE pid = pg_backend_pid() AND locktype = 'relation' AND relation <> 'pg_locks'::regclass) x ORDER BY l COLLATE \"C\"",
    )
    .into_iter()
    .map(|r| r[0].clone().unwrap_or_default())
    .collect();
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    out
}

#[test]
fn statements_on_a_parent_lock_its_children() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE lp (a int PRIMARY KEY); CREATE TABLE lc (b int) INHERITS (lp); CREATE INDEX lc_b ON lc (b)")
        .expect("tables");
    assert_eq!(
        locks_of(&mut c, "SELECT * FROM lp"),
        ["lc AccessShareLock", "lc_b AccessShareLock", "lp AccessShareLock", "lp_pkey AccessShareLock"]
    );
    assert_eq!(locks_of(&mut c, "SELECT * FROM ONLY lp"), ["lp AccessShareLock", "lp_pkey AccessShareLock"]);
    assert_eq!(
        locks_of(&mut c, "UPDATE lp SET a = a"),
        ["lc RowExclusiveLock", "lc_b RowExclusiveLock", "lp RowExclusiveLock", "lp_pkey RowExclusiveLock"]
    );
    assert_eq!(locks_of(&mut c, "DELETE FROM ONLY lp"), ["lp RowExclusiveLock", "lp_pkey RowExclusiveLock"]);
    assert_eq!(locks_of(&mut c, "LOCK TABLE lp IN SHARE MODE"), ["lc ShareLock", "lp ShareLock"]);
    assert_eq!(locks_of(&mut c, "LOCK TABLE ONLY lp IN SHARE MODE"), ["lp ShareLock"]);
}

#[test]
fn parent_policies_and_privileges_cover_children() {
    let (_db, mut c) = setup();
    let role = "inh_rls_user";
    let _ = c.batch_execute(&format!("DROP OWNED BY {role}; DROP ROLE IF EXISTS {role}"));
    c.batch_execute(&format!(
        "CREATE ROLE {role};
         CREATE TABLE rp (id int, owner text); CREATE TABLE rc (x int) INHERITS (rp);
         INSERT INTO rp VALUES (1, '{role}'), (2, 'other'); INSERT INTO rc VALUES (3, '{role}', 0), (4, 'other', 0);
         ALTER TABLE rp ENABLE ROW LEVEL SECURITY; CREATE POLICY own ON rp USING (owner = current_user);
         ALTER TABLE rc ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, UPDATE, DELETE ON rp TO {role}"
    ))
    .expect("setup");
    c.batch_execute(&format!("SET ROLE {role}")).expect("set role");
    // The parent's policies apply to the children's rows; no privilege on rc is needed.
    assert_eq!(rows(&mut c, "SELECT id FROM rp ORDER BY id"), [["1"], ["3"]]);
    assert_eq!(c.execute("UPDATE rp SET id = id + 10", &[]).expect("update"), 2);
    assert_eq!(c.execute("DELETE FROM rp WHERE id > 12", &[]).expect("delete"), 1);
    let e = expect_code(c.query("SELECT * FROM rc", &[]), "42501");
    assert_eq!(message(&e), "permission denied for table rc");
    c.batch_execute("RESET ROLE").expect("reset");
    assert_eq!(rows(&mut c, "SELECT id, owner FROM rp ORDER BY id"), [["2", "other"], ["4", "other"], ["11", role]]);
    c.batch_execute(&format!("DROP TABLE rp CASCADE; DROP ROLE {role}")).expect("cleanup");
}

/// `NO INHERIT` CHECK constraints: recorded (`connoinherit`, `pg_get_constraintdef`) from table-
/// and column-level CHECKs and ADD CONSTRAINT (with NOT VALID in either order), not copied to
/// children nor enforced on their rows, and Postgres' merge errors and partitioned-table error.
#[test]
fn no_inherit_checks() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int CHECK (a > 0) NO INHERIT, b int, CONSTRAINT pb CHECK (b > 0) NO INHERIT, CHECK (a < 1000) NO INHERIT);
         ALTER TABLE p ADD CONSTRAINT nv1 CHECK (b < 100) NO INHERIT NOT VALID;
         ALTER TABLE p ADD CONSTRAINT nv2 CHECK (b < 200) NOT VALID NO INHERIT;
         ALTER TABLE p ADD CONSTRAINT nv3 CHECK (b < 300) NOT VALID;
         ALTER TABLE p ADD CHECK (b <> 7) NO INHERIT",
    )
    .expect("schema");
    let defs = "SELECT conname::text, connoinherit::text, convalidated::text, pg_get_constraintdef(oid)
        FROM pg_constraint WHERE conrelid = 'p'::regclass ORDER BY 1";
    assert_eq!(
        rows(&mut c, defs),
        [
            ["nv1", "true", "false", "CHECK ((b < 100)) NO INHERIT NOT VALID"],
            ["nv2", "true", "false", "CHECK ((b < 200)) NO INHERIT NOT VALID"],
            ["nv3", "false", "false", "CHECK ((b < 300)) NOT VALID"],
            ["p_a_check", "true", "true", "CHECK ((a > 0)) NO INHERIT"],
            ["p_a_check1", "true", "true", "CHECK ((a < 1000)) NO INHERIT"],
            ["p_b_check", "true", "true", "CHECK ((b <> 7)) NO INHERIT"],
            ["pb", "true", "true", "CHECK ((b > 0)) NO INHERIT"],
        ]
    );
    c.batch_execute("ALTER TABLE p VALIDATE CONSTRAINT nv1").expect("validate");
    assert_eq!(
        rows(&mut c, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'nv1'"),
        [["CHECK ((b < 100)) NO INHERIT"]]
    );
    let e = expect_code(c.batch_execute("INSERT INTO p VALUES (0, 1)"), "23514");
    assert_eq!(message(&e), "new row for relation \"p\" violates check constraint \"p_a_check\"");

    // Children (by INHERITS or ALTER TABLE ... INHERIT) get only nv3, and take rows p rejects.
    c.batch_execute(
        "CREATE TABLE c1 () INHERITS (p); CREATE TABLE c2 (a int, b int, CONSTRAINT nv3 CHECK (b < 300)); ALTER TABLE c2 INHERIT p",
    )
    .expect("children");
    let child = "SELECT conrelid::regclass::text, conname::text, connoinherit::text FROM pg_constraint
        WHERE conrelid IN ('c1'::regclass, 'c2'::regclass) ORDER BY 1, 2";
    assert_eq!(rows(&mut c, child), [["c1", "nv3", "false"], ["c2", "nv3", "false"]]);
    c.batch_execute("INSERT INTO c1 VALUES (-1, 7); INSERT INTO c2 VALUES (5000, -1)").expect("not enforced on children");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM p"), [["2"]]);
    // ONLY is fine for a NO INHERIT check, and the children still do not get it.
    c.batch_execute(
        "ALTER TABLE ONLY p ADD CONSTRAINT o CHECK (a <> 3) NO INHERIT; ALTER TABLE p ADD CONSTRAINT r CHECK (a <> 4) NO INHERIT",
    )
    .expect("parent-only checks");
    assert_eq!(rows(&mut c, child), [["c1", "nv3", "false"], ["c2", "nv3", "false"]]);

    // Merging with a same-named constraint whose NO INHERIT differs.
    c.batch_execute("CREATE TABLE q (a int, CONSTRAINT k CHECK (a > 0))").expect("q");
    let e = expect_code(c.batch_execute("CREATE TABLE m1 (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (q)"), "42P17");
    assert_eq!(message(&e), "constraint \"k\" conflicts with inherited constraint on relation \"m1\"");
    let e = expect_code(c.batch_execute("CREATE TABLE m1 (CONSTRAINT k CHECK (a > 1) NO INHERIT) INHERITS (q)"), "42710");
    assert_eq!(message(&e), "constraint \"k\" for relation \"m1\" already exists");
    c.batch_execute("CREATE TABLE m2 (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT)").expect("m2");
    let e = expect_code(c.batch_execute("ALTER TABLE m2 INHERIT q"), "42P17");
    assert_eq!(message(&e), "constraint \"k\" conflicts with non-inherited constraint on child table \"m2\"");
    c.batch_execute("CREATE TABLE m3 (a int, CONSTRAINT k CHECK (a > 1) NO INHERIT)").expect("m3");
    let e = expect_code(c.batch_execute("ALTER TABLE m3 INHERIT q"), "42804");
    assert_eq!(message(&e), "child table \"m3\" has different definition for check constraint \"k\"");

    c.batch_execute("CREATE TABLE p4 (a int); CREATE TABLE c4 () INHERITS (p4); ALTER TABLE c4 ADD CONSTRAINT k CHECK (a > 0) NO INHERIT")
        .expect("p4");
    let e = expect_code(c.batch_execute("ALTER TABLE p4 ADD CONSTRAINT k CHECK (a > 0)"), "42P17");
    assert_eq!(message(&e), "constraint \"k\" conflicts with non-inherited constraint on relation \"c4\"");
    let e = expect_code(c.batch_execute("ALTER TABLE p4 ADD CONSTRAINT k CHECK (a > 1)"), "42710");
    assert_eq!(message(&e), "constraint \"k\" for relation \"c4\" already exists");

    c.batch_execute("CREATE TABLE p5 (a int); CREATE TABLE c5 () INHERITS (p5); ALTER TABLE p5 ADD CONSTRAINT k CHECK (a > 0)")
        .expect("p5");
    let e = expect_code(c.batch_execute("ALTER TABLE c5 ADD CONSTRAINT k CHECK (a > 0) NO INHERIT"), "42P17");
    assert_eq!(message(&e), "constraint \"k\" conflicts with inherited constraint on relation \"c5\"");
    let e = expect_code(c.batch_execute("ALTER TABLE c5 ADD CONSTRAINT k CHECK (a > 1) NO INHERIT"), "42710");
    assert_eq!(message(&e), "constraint \"k\" for relation \"c5\" already exists");
    // The same constraint without NO INHERIT merges into the inherited one, which becomes local.
    assert_eq!(
        notices(&db, &mut c, "ALTER TABLE c5 ADD CONSTRAINT k CHECK (a > 0)"),
        ["merging constraint \"k\" with inherited definition"]
    );
    assert_eq!(
        rows(&mut c, "SELECT conislocal::text, coninhcount::text, connoinherit::text FROM pg_constraint WHERE conrelid = 'c5'::regclass"),
        [["true", "1", "false"]]
    );
    let e = expect_code(c.batch_execute("ALTER TABLE c5 ADD CONSTRAINT k CHECK (a > 0)"), "42710");
    assert_eq!(message(&e), "constraint \"k\" for relation \"c5\" already exists");

    // A NO INHERIT parent constraint leaves a same-named child constraint alone.
    c.batch_execute(
        "CREATE TABLE pn (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT);
         CREATE TABLE cn1 (a int, CONSTRAINT k CHECK (a > 5) NO INHERIT) INHERITS (pn);
         CREATE TABLE cn2 (a int, CONSTRAINT k CHECK (a > 5)) INHERITS (pn)",
    )
    .expect("pn");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conislocal::text, coninhcount::text, connoinherit::text, pg_get_constraintdef(oid)
             FROM pg_constraint WHERE conrelid IN ('cn1'::regclass, 'cn2'::regclass) ORDER BY 1"
        ),
        [["cn1", "true", "0", "true", "CHECK ((a > 5)) NO INHERIT"], ["cn2", "true", "0", "false", "CHECK ((a > 5))"]]
    );

    // Partitioned tables take no NO INHERIT check; their partitions may.
    let e = expect_code(c.batch_execute("CREATE TABLE pt (a int, CHECK (a > 0) NO INHERIT) PARTITION BY LIST (a)"), "42P16");
    assert_eq!(message(&e), "cannot add NO INHERIT constraint to partitioned table \"pt\"");
    let e = expect_code(c.batch_execute("CREATE TABLE pt (a int CHECK (a > 0) NO INHERIT) PARTITION BY LIST (a)"), "42P16");
    assert_eq!(message(&e), "cannot add NO INHERIT constraint to partitioned table \"pt\"");
    c.batch_execute("CREATE TABLE pt (a int) PARTITION BY LIST (a)").expect("pt");
    let e = expect_code(c.batch_execute("ALTER TABLE pt ADD CONSTRAINT x CHECK (a > 0) NO INHERIT"), "42P16");
    assert_eq!(message(&e), "cannot add NO INHERIT constraint to partitioned table \"pt\"");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY pt ADD CONSTRAINT x CHECK (a > 0) NO INHERIT"), "42P16");
    assert_eq!(message(&e), "cannot add NO INHERIT constraint to partitioned table \"pt\"");
    c.batch_execute(
        "CREATE TABLE pt1 PARTITION OF pt (CONSTRAINT z CHECK (a > 0) NO INHERIT) FOR VALUES IN (1);
         CREATE TABLE pt2 PARTITION OF pt FOR VALUES IN (2);
         ALTER TABLE pt2 ADD CONSTRAINT y CHECK (a > 0) NO INHERIT",
    )
    .expect("partitions");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text, connoinherit::text, pg_get_constraintdef(oid)
             FROM pg_constraint WHERE conrelid IN ('pt1'::regclass, 'pt2'::regclass) ORDER BY 1"
        ),
        [["pt1", "z", "true", "CHECK ((a > 0)) NO INHERIT"], ["pt2", "y", "true", "CHECK ((a > 0)) NO INHERIT"]]
    );
}

/// NOT NULL constraints marked NO INHERIT: column and table forms, catalog (`connoinherit`,
/// `pg_get_constraintdef`), no propagation to children, partition rule, conflicts, ALTER/DROP.
#[test]
fn not_null_no_inherit() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE n1 (a int NOT NULL NO INHERIT, b int, CONSTRAINT bn NOT NULL b NO INHERIT);
         CREATE TABLE n2 (a int, CONSTRAINT x NOT NULL a NO INHERIT);
         CREATE TABLE n3 (a int NOT NULL, CONSTRAINT t NOT NULL a);
         CREATE TABLE n4 (a int CONSTRAINT c NOT NULL NO INHERIT);
         CREATE TABLE n5 (a int, NOT NULL a NO INHERIT);",
    )
    .expect("create");
    let q = "SELECT conrelid::regclass::text, conname::text, connoinherit::text, conislocal::text, coninhcount::text,
                    convalidated::text, pg_get_constraintdef(oid)
             FROM pg_constraint WHERE contype = 'n'
               AND conrelid IN ('n1'::regclass, 'n2'::regclass, 'n3'::regclass, 'n4'::regclass, 'n5'::regclass) ORDER BY 1, 2";
    assert_eq!(
        rows(&mut c, q),
        [
            ["n1", "bn", "true", "true", "0", "true", "NOT NULL b NO INHERIT"],
            ["n1", "n1_a_not_null", "true", "true", "0", "true", "NOT NULL a NO INHERIT"],
            ["n2", "x", "true", "true", "0", "true", "NOT NULL a NO INHERIT"],
            ["n3", "t", "false", "true", "0", "true", "NOT NULL a"],
            ["n4", "c", "true", "true", "0", "true", "NOT NULL a NO INHERIT"],
            ["n5", "n5_a_not_null", "true", "true", "0", "true", "NOT NULL a NO INHERIT"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT attrelid::regclass::text, attname, attnotnull::text FROM pg_attribute
             WHERE attrelid IN ('n1'::regclass, 'n2'::regclass) AND attnum > 0 ORDER BY 1, attnum"
        ),
        [["n1", "a", "true"], ["n1", "b", "true"], ["n2", "a", "true"]]
    );

    // A NOT NULL NO INHERIT parent constraint is not copied to children.
    c.batch_execute("CREATE TABLE pn (a int NOT NULL NO INHERIT); CREATE TABLE cn () INHERITS (pn)").expect("inherit");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text, connoinherit::text FROM pg_constraint
                      WHERE contype = 'n' AND conrelid IN ('pn'::regclass, 'cn'::regclass) ORDER BY 1"
        ),
        [["pn", "pn_a_not_null", "true"]]
    );
    c.batch_execute("INSERT INTO cn VALUES (NULL)").expect("child column is nullable");
    let e = expect_code(c.batch_execute("INSERT INTO pn VALUES (NULL)"), "23502");
    assert_eq!(message(&e), "null value in column \"a\" of relation \"pn\" violates not-null constraint");
    let e = expect_code(c.batch_execute("ALTER TABLE pn ALTER COLUMN a SET NOT NULL"), "0A000");
    assert_eq!(message(&e), "cannot change NO INHERIT status of NOT NULL constraint \"pn_a_not_null\" on relation \"pn\"");
    c.batch_execute("ALTER TABLE pn ALTER COLUMN a DROP NOT NULL").expect("drop not null");
    assert!(rows(&mut c, "SELECT 1 FROM pg_constraint WHERE conrelid = 'pn'::regclass AND contype = 'n'").is_empty());

    // ALTER TABLE ADD CONSTRAINT ... NOT NULL [NO INHERIT] and named collisions.
    c.batch_execute("ALTER TABLE pn ADD CONSTRAINT k NOT NULL a NO INHERIT").expect("add no inherit");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conname::text, connoinherit::text, pg_get_constraintdef(oid) FROM pg_constraint
                      WHERE conrelid = 'pn'::regclass AND contype = 'n'"
        ),
        [["k", "true", "NOT NULL a NO INHERIT"]]
    );
    let e = expect_code(c.batch_execute("ALTER TABLE pn ADD CONSTRAINT k2 NOT NULL a NO INHERIT"), "55000");
    assert_eq!(message(&e), "cannot create not-null constraint \"k2\" on column \"a\" of table \"pn\"");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("A not-null constraint named \"k\" already exists for this column."));
    let e = expect_code(c.batch_execute("ALTER TABLE pn ADD CONSTRAINT k2 NOT NULL a"), "55000");
    assert_eq!(message(&e), "cannot change NO INHERIT status of NOT NULL constraint \"k\" on relation \"pn\"");
    assert!(e.as_db_error().and_then(|d| d.hint()).is_some());
    c.batch_execute("ALTER TABLE pn RENAME CONSTRAINT k TO kk; ALTER TABLE pn DROP CONSTRAINT kk").expect("rename/drop");
    assert!(rows(&mut c, "SELECT 1 FROM pg_constraint WHERE conrelid = 'pn'::regclass AND contype = 'n'").is_empty());

    // Conflicts in CREATE TABLE NOT NULL declarations.
    let e = expect_code(c.batch_execute("CREATE TABLE bad1 (a int NOT NULL NO INHERIT, CONSTRAINT an NOT NULL a)"), "42601");
    assert_eq!(message(&e), "conflicting NO INHERIT declaration for not-null constraint on column \"a\"");
    let e = expect_code(c.batch_execute("CREATE TABLE bad2 (a int CONSTRAINT c NOT NULL, CONSTRAINT x NOT NULL a)"), "42601");
    assert_eq!(message(&e), "conflicting not-null constraint names \"c\" and \"x\"");
    let e = expect_code(c.batch_execute("CREATE TABLE bad3 (a int NOT NULL, CONSTRAINT x NOT NULL a NO INHERIT)"), "42601");
    assert_eq!(message(&e), "conflicting NO INHERIT declaration for not-null constraint on column \"a\"");
    let e = expect_code(c.batch_execute("CREATE TABLE bad4 (a int NOT NULL NULL)"), "42601");
    assert_eq!(message(&e), "conflicting NULL/NOT NULL declarations for column \"a\" of table \"bad4\"");
    expect_code(c.batch_execute("CREATE TABLE bad5 (a int NULL NO INHERIT)"), "42601");
    let e = expect_code(c.batch_execute("CREATE TABLE bad6 (a int, CONSTRAINT nope NOT NULL missing)"), "42703");
    assert_eq!(message(&e), "column \"missing\" of relation \"bad6\" does not exist");

    // A child may not add NO INHERIT over an inherited NOT NULL constraint.
    c.batch_execute("CREATE TABLE qp (a int NOT NULL); CREATE TABLE qc () INHERITS (qp)").expect("qp");
    let e = expect_code(c.batch_execute("CREATE TABLE qn (a int NOT NULL NO INHERIT) INHERITS (qp)"), "42804");
    assert_eq!(message(&e), "cannot define not-null constraint with NO INHERIT on column \"a\"");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("The column has an inherited not-null constraint."));
    let e = expect_code(c.batch_execute("ALTER TABLE qc ADD CONSTRAINT x NOT NULL a NO INHERIT"), "55000");
    assert_eq!(message(&e), "cannot change NO INHERIT status of NOT NULL constraint \"qp_a_not_null\" on relation \"qc\"");

    // Partitioned tables take no NO INHERIT NOT NULL; leaf partitions may add one on a nullable column.
    let e = expect_code(c.batch_execute("CREATE TABLE pt (a int NOT NULL NO INHERIT) PARTITION BY LIST (a)"), "0A000");
    assert_eq!(message(&e), "not-null constraints on partitioned tables cannot be NO INHERIT");
    c.batch_execute("CREATE TABLE pt2 (a int) PARTITION BY LIST (a)").expect("pt2");
    let e = expect_code(c.batch_execute("ALTER TABLE pt2 ADD CONSTRAINT x NOT NULL a NO INHERIT"), "0A000");
    assert_eq!(message(&e), "not-null constraints on partitioned tables cannot be NO INHERIT");
    c.batch_execute("CREATE TABLE pt2_1 PARTITION OF pt2 (CONSTRAINT y NOT NULL a NO INHERIT) FOR VALUES IN (1)").expect("leaf");
    assert_eq!(
        rows(&mut c, "SELECT conrelid::regclass::text, conname::text, connoinherit::text, connoislocal::text FROM (SELECT c.*, conislocal AS connoislocal FROM pg_constraint c) x
                      WHERE contype = 'n' AND conrelid = 'pt2_1'::regclass"),
        [["pt2_1", "y", "true", "true"]]
    );
    c.batch_execute("CREATE TABLE pt3 (a int NOT NULL) PARTITION BY LIST (a)").expect("pt3");
    let e =
        expect_code(c.batch_execute("CREATE TABLE pt3_1 PARTITION OF pt3 (CONSTRAINT z NOT NULL a NO INHERIT) FOR VALUES IN (1)"), "42804");
    assert_eq!(message(&e), "cannot define not-null constraint with NO INHERIT on column \"a\"");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("The column has an inherited not-null constraint."));

    // Inherited NOT NULL names: a local declaration names the child's constraint; renaming or
    // dropping on the parent reaches the child, ONLY dropping leaves the child's copy local.
    c.batch_execute(
        "CREATE TABLE lp (a int NOT NULL);
         CREATE TABLE lc (a int CONSTRAINT x NOT NULL) INHERITS (lp)",
    )
    .expect("local name");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text, conislocal::text, coninhcount::text FROM pg_constraint
                      WHERE contype = 'n' AND conrelid IN ('lp'::regclass, 'lc'::regclass) ORDER BY 1"
        ),
        [["lc", "x", "true", "1"], ["lp", "lp_a_not_null", "true", "0"]]
    );
    // Renaming the parent looks the inherited copy up by the parent's constraint name; the
    // child's locally named constraint makes that fail.
    let e = expect_code(c.batch_execute("ALTER TABLE lp RENAME CONSTRAINT lp_a_not_null TO y"), "42704");
    assert_eq!(message(&e), "constraint \"lp_a_not_null\" for table \"lc\" does not exist");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text, conislocal::text, coninhcount::text FROM pg_constraint
                      WHERE contype = 'n' AND conrelid IN ('lp'::regclass, 'lc'::regclass) ORDER BY 1"
        ),
        [["lc", "x", "true", "1"], ["lp", "lp_a_not_null", "true", "0"]]
    );
    c.batch_execute(
        "CREATE TABLE rp (a int NOT NULL);
         CREATE TABLE rc () INHERITS (rp);
         ALTER TABLE rp RENAME CONSTRAINT rp_a_not_null TO rn",
    )
    .expect("rename inherited");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text, conislocal::text, coninhcount::text FROM pg_constraint
                      WHERE contype = 'n' AND conrelid IN ('rp'::regclass, 'rc'::regclass) ORDER BY 1"
        ),
        [["rc", "rn", "false", "1"], ["rp", "rn", "true", "0"]]
    );
    c.batch_execute("ALTER TABLE rp DROP CONSTRAINT rn").expect("drop inherited");
    assert!(rows(&mut c, "SELECT 1 FROM pg_constraint WHERE contype = 'n' AND conrelid IN ('rp'::regclass, 'rc'::regclass)").is_empty());
    c.batch_execute(
        "CREATE TABLE nip (a int NOT NULL NO INHERIT);
         CREATE TABLE nic () INHERITS (nip);
         ALTER TABLE nip RENAME CONSTRAINT nip_a_not_null TO nix",
    )
    .expect("rename no inherit");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text FROM pg_constraint
                      WHERE contype = 'n' AND conrelid IN ('nip'::regclass, 'nic'::regclass) ORDER BY 1"
        ),
        [["nip", "nix"]]
    );
    c.batch_execute(
        "CREATE TABLE op (a int NOT NULL);
         CREATE TABLE oc () INHERITS (op);
         ALTER TABLE ONLY op DROP CONSTRAINT op_a_not_null",
    )
    .expect("only drop");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, conname::text, conislocal::text, coninhcount::text FROM pg_constraint
                      WHERE contype = 'n' AND conrelid IN ('op'::regclass, 'oc'::regclass) ORDER BY 1"
        ),
        [["oc", "op_a_not_null", "true", "0"]]
    );
}

/// Notices raised before a failing statement are delivered before the error: simple protocol,
/// extended protocol, multiple notices, CREATE SCHEMA elements, and rollback to a savepoint.
#[test]
fn notices_before_error() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE q (a int, CONSTRAINT k CHECK (a > 0))").expect("q");
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("CREATE TABLE m (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (q)");
    assert_eq!(r.errors, ["42P17"]);
    assert_eq!(r.notices, ["merging column \"a\" with inherited definition"]);

    let r = raw.pipeline(&["CREATE TABLE mx (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (q)"]);
    assert_eq!(r.errors, ["42P17"]);
    assert_eq!(r.notices, ["merging column \"a\" with inherited definition"]);

    // Two column-merge notices before the constraint conflict.
    c.batch_execute("CREATE TABLE mp (a int, b int, CONSTRAINT k CHECK (a > 0))").expect("mp");
    let r = raw.query("CREATE TABLE m2 (b int, a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (mp)");
    assert_eq!(r.errors, ["42P17"]);
    assert_eq!(
        r.notices,
        [
            "moving and merging column \"b\" with inherited definition\nUser-specified column moved to the position of the inherited column.",
            "moving and merging column \"a\" with inherited definition\nUser-specified column moved to the position of the inherited column."
        ]
    );

    // CREATE SCHEMA elements return early from statement execution; the notice is still sent.
    c.batch_execute("CREATE TABLE public.qq (a int, CONSTRAINT kk CHECK (a > 0))").expect("qq");
    let r = raw.query("CREATE SCHEMA s CREATE TABLE m (a int, CONSTRAINT kk CHECK (a > 0) NO INHERIT) INHERITS (public.qq)");
    assert_eq!(r.errors, ["42P17"]);
    assert_eq!(r.notices, ["merging column \"a\" with inherited definition"]);

    // Inside a transaction and a savepoint, the notice arrives before the error and the block
    // can roll back to the savepoint.
    assert!(raw.query("BEGIN").errors.is_empty());
    assert!(raw.query("SAVEPOINT sp").errors.is_empty());
    let r = raw.query("CREATE TABLE m3 (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (q)");
    assert_eq!(r.errors, ["42P17"]);
    assert_eq!(r.notices, ["merging column \"a\" with inherited definition"]);
    assert_eq!(r.status, b'E');
    let r = raw.query("ROLLBACK TO SAVEPOINT sp");
    assert!(r.errors.is_empty());
    assert!(r.notices.is_empty());
    assert_eq!(r.status, b'T');
    assert!(raw.query("COMMIT").errors.is_empty());
}

/// ALTER TABLE ONLY reports duplicate constraint names before the missing-child error.
#[test]
fn only_add_constraint_error_precedence() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE c (a int, CONSTRAINT k CHECK (a > 0)); CREATE TABLE d () INHERITS (c)").expect("c");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY c ADD CONSTRAINT k CHECK (a > 1)"), "42710");
    assert_eq!(message(&e), "constraint \"k\" for relation \"c\" already exists");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY c ADD CONSTRAINT k CHECK (a > 0)"), "42710");
    assert_eq!(message(&e), "constraint \"k\" for relation \"c\" already exists");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY c ADD CONSTRAINT k2 CHECK (a > 0)"), "42P16");
    assert_eq!(message(&e), "constraint must be added to child tables too");

    // NOT NULL constraint names are in the same per-relation namespace.
    c.batch_execute("CREATE TABLE oc2 (a int NOT NULL); CREATE TABLE od2 () INHERITS (oc2)").expect("oc2");
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY oc2 ADD CONSTRAINT oc2_a_not_null CHECK (a > 0)"), "42710");
    assert_eq!(message(&e), "constraint \"oc2_a_not_null\" for relation \"oc2\" already exists");
    let e = expect_code(c.batch_execute("ALTER TABLE oc2 ADD CONSTRAINT oc2_a_not_null CHECK (a > 0)"), "42710");
    assert_eq!(message(&e), "constraint \"oc2_a_not_null\" for relation \"oc2\" already exists");
}

/// NOT NULL constraint names share the relation's constraint namespace with CHECK, UNIQUE,
/// PRIMARY KEY, FOREIGN KEY and other NOT NULL constraints, while plain index names do not.
#[test]
fn not_null_constraint_namespace() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE chk (a int, CONSTRAINT x CHECK (a > 0));
         CREATE TABLE uq (a int, b int, CONSTRAINT uq_x UNIQUE (a));
         CREATE TABLE pk (a int, b int, CONSTRAINT pk_x PRIMARY KEY (a));
         CREATE TABLE refp (id int PRIMARY KEY);
         CREATE TABLE fk (a int, b int, rid int, CONSTRAINT fk_x FOREIGN KEY (rid) REFERENCES refp(id));
         CREATE TABLE nn (a int CONSTRAINT nn_x NOT NULL, b int);
         CREATE TABLE icp (a int, CONSTRAINT ic_x CHECK (a > 0));
         CREATE TABLE icc () INHERITS (icp);
         CREATE TABLE idx (a int, b int);
         CREATE INDEX idx_x ON idx (a);",
    )
    .expect("schema");
    for (sql, rel, name) in [
        ("ALTER TABLE chk ADD CONSTRAINT x NOT NULL a", "chk", "x"),
        ("ALTER TABLE uq ADD CONSTRAINT uq_x NOT NULL b", "uq", "uq_x"),
        ("ALTER TABLE pk ADD CONSTRAINT pk_x NOT NULL b", "pk", "pk_x"),
        ("ALTER TABLE fk ADD CONSTRAINT fk_x NOT NULL b", "fk", "fk_x"),
        ("ALTER TABLE nn ADD CONSTRAINT nn_x NOT NULL b", "nn", "nn_x"),
        ("ALTER TABLE icc ADD CONSTRAINT ic_x NOT NULL a", "icc", "ic_x"),
    ] {
        let e = expect_code(c.batch_execute(sql), "42710");
        assert_eq!(message(&e), format!("constraint \"{name}\" for relation \"{rel}\" already exists"));
    }
    // A plain index name is not a constraint name.
    c.batch_execute("ALTER TABLE idx ADD CONSTRAINT idx_x NOT NULL b").expect("index name is not a constraint");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conname::text, connoinherit::text, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'idx'::regclass AND contype = 'n'"
        ),
        [["idx_x", "false", "NOT NULL b"]]
    );
    // An existing same-column NOT NULL with a different name takes precedence.
    c.batch_execute("CREATE TABLE n3 (a int NOT NULL, b int, CONSTRAINT ck CHECK (b > 0))").expect("n3");
    let e = expect_code(c.batch_execute("ALTER TABLE n3 ADD CONSTRAINT ck NOT NULL a"), "55000");
    assert_eq!(message(&e), "cannot create not-null constraint \"ck\" on column \"a\" of table \"n3\"");
    assert_eq!(
        e.as_db_error().and_then(|d| d.detail()),
        Some("A not-null constraint named \"n3_a_not_null\" already exists for this column.")
    );

    // Partitioned tables follow the same namespace and NO INHERIT precedence.
    c.batch_execute("CREATE TABLE pt (a int, b int, CONSTRAINT x CHECK (b > 0)) PARTITION BY LIST (a)").expect("pt");
    let e = expect_code(c.batch_execute("ALTER TABLE pt ADD CONSTRAINT x NOT NULL a"), "42710");
    assert_eq!(message(&e), "constraint \"x\" for relation \"pt\" already exists");
    let e = expect_code(c.batch_execute("ALTER TABLE pt ADD CONSTRAINT x NOT NULL a NO INHERIT"), "0A000");
    assert_eq!(message(&e), "not-null constraints on partitioned tables cannot be NO INHERIT");

    // Duplicate named NOT NULL constraints in CREATE TABLE (column- and table-level forms).
    let e = expect_code(c.batch_execute("CREATE TABLE dup1 (a int CONSTRAINT x NOT NULL, b int CONSTRAINT x NOT NULL)"), "42710");
    assert_eq!(message(&e), "constraint \"x\" for relation \"dup1\" already exists");
    let e = expect_code(c.batch_execute("CREATE TABLE dup2 (a int, b int, CONSTRAINT x NOT NULL a, CONSTRAINT x NOT NULL b)"), "42710");
    assert_eq!(message(&e), "constraint \"x\" for relation \"dup2\" already exists");
    // A named NOT NULL constraint also blocks a later CHECK of the same name.
    c.batch_execute("CREATE TABLE cn (a int CONSTRAINT cnn NOT NULL)").expect("cn");
    let e = expect_code(c.batch_execute("ALTER TABLE cn ADD CONSTRAINT cnn CHECK (a > 0)"), "42710");
    assert_eq!(message(&e), "constraint \"cnn\" for relation \"cn\" already exists");
}

/// Unnamed NOT NULL constraints get `ChooseConstraintName` suffixes when their default name
/// collides in the relation or schema; explicit names still fail with 42710.
#[test]
fn not_null_auto_names_follow_choose_constraint_name() {
    let (_db, mut c) = setup();
    let cons = |c: &mut postgres::Client, rel: &str| {
        rows(
            c,
            &format!(
                "SELECT conname::text, contype::text FROM pg_constraint
                 WHERE conrelid = '{rel}'::regclass ORDER BY 1"
            ),
        )
    };
    // ALTER TABLE ADD NOT NULL and CREATE TABLE (table and column constraint forms).
    c.batch_execute("CREATE TABLE defx (a int, CONSTRAINT defx_a_not_null CHECK (a > 0))").expect("defx");
    c.batch_execute("ALTER TABLE defx ADD NOT NULL a").expect("add not null");
    assert_eq!(cons(&mut c, "defx"), [["defx_a_not_null", "c"], ["defx_a_not_null1", "n"]]);

    c.batch_execute("CREATE TABLE defx2 (a int, CONSTRAINT defx2_a_not_null CHECK (a > 0), NOT NULL a)").expect("defx2");
    assert_eq!(cons(&mut c, "defx2"), [["defx2_a_not_null", "c"], ["defx2_a_not_null1", "n"]]);

    c.batch_execute("CREATE TABLE zz (a int NOT NULL, CONSTRAINT zz_a_not_null CHECK (a > 0))").expect("zz");
    assert_eq!(cons(&mut c, "zz"), [["zz_a_not_null", "c"], ["zz_a_not_null1", "n"]]);

    // Suffix hierarchy picks the first free numeric suffix.
    c.batch_execute(
        "CREATE TABLE h (a int, CONSTRAINT h_a_not_null CHECK (a > 0), CONSTRAINT h_a_not_null1 CHECK (a > 1));
         ALTER TABLE h ADD NOT NULL a",
    )
    .expect("h");
    assert_eq!(cons(&mut c, "h"), [["h_a_not_null", "c"], ["h_a_not_null1", "c"], ["h_a_not_null2", "n"]]);
    c.batch_execute("CREATE TABLE h3 (a int, CONSTRAINT h3_a_not_null CHECK (a > 0), CONSTRAINT h3_a_not_null2 CHECK (a > 1), NOT NULL a)")
        .expect("h3");
    assert_eq!(cons(&mut c, "h3"), [["h3_a_not_null", "c"], ["h3_a_not_null1", "n"], ["h3_a_not_null2", "c"]]);

    // Primary key, serial and identity columns' implicit NOT NULL constraints are auto-named too.
    c.batch_execute("CREATE TABLE pk1 (a int, CONSTRAINT pk1_a_not_null CHECK (a > 0), PRIMARY KEY (a))").expect("pk1");
    assert_eq!(cons(&mut c, "pk1"), [["pk1_a_not_null", "c"], ["pk1_a_not_null1", "n"], ["pk1_pkey", "p"]]);
    c.batch_execute("CREATE TABLE ser1 (a serial, CONSTRAINT ser1_a_not_null CHECK (a > 0))").expect("ser1");
    assert_eq!(cons(&mut c, "ser1"), [["ser1_a_not_null", "c"], ["ser1_a_not_null1", "n"]]);
    c.batch_execute("CREATE TABLE id1 (a int GENERATED ALWAYS AS IDENTITY, CONSTRAINT id1_a_not_null CHECK (a > 0))").expect("id1");
    assert_eq!(cons(&mut c, "id1"), [["id1_a_not_null", "c"], ["id1_a_not_null1", "n"]]);

    // Explicit names still collide with the relation's constraint namespace.
    c.batch_execute("CREATE TABLE ex1 (a int, CONSTRAINT ex1_a_not_null CHECK (a > 0))").expect("ex1");
    let e = expect_code(c.batch_execute("ALTER TABLE ex1 ADD CONSTRAINT ex1_a_not_null NOT NULL a"), "42710");
    assert_eq!(message(&e), "constraint \"ex1_a_not_null\" for relation \"ex1\" already exists");
    c.batch_execute("CREATE TABLE ex2 (a int, CONSTRAINT ex2_a_not_null CHECK (a > 0))").expect("ex2");
    let e = expect_code(c.batch_execute("ALTER TABLE ex2 ADD COLUMN a int NOT NULL"), "42701");
    assert_eq!(message(&e), "column \"a\" of relation \"ex2\" already exists");

    // SET NOT NULL and ADD COLUMN ... NOT NULL use the same naming; dropping/re-adding picks
    // the first free suffix.
    c.batch_execute("CREATE TABLE s1 (a int, CONSTRAINT s1_a_not_null CHECK (a > 0))").expect("s1");
    c.batch_execute("ALTER TABLE s1 ALTER COLUMN a SET NOT NULL").expect("set not null");
    assert_eq!(cons(&mut c, "s1"), [["s1_a_not_null", "c"], ["s1_a_not_null1", "n"]]);
    c.batch_execute("ALTER TABLE s1 ALTER COLUMN a DROP NOT NULL; ALTER TABLE s1 ALTER COLUMN a SET NOT NULL").expect("re-set");
    assert_eq!(cons(&mut c, "s1"), [["s1_a_not_null", "c"], ["s1_a_not_null1", "n"]]);
    c.batch_execute("CREATE TABLE s2 (a int, CONSTRAINT s2_a_not_null CHECK (a > 0)); ALTER TABLE s2 ADD CONSTRAINT kk NOT NULL a")
        .expect("explicit free name");
    assert_eq!(cons(&mut c, "s2"), [["kk", "n"], ["s2_a_not_null", "c"]]);
    c.batch_execute("CREATE TABLE s4 (a int, CONSTRAINT s4_c_not_null CHECK (a > 0))").expect("s4");
    c.batch_execute("ALTER TABLE s4 ADD COLUMN c int NOT NULL").expect("add column");
    assert_eq!(cons(&mut c, "s4"), [["s4_c_not_null", "c"], ["s4_c_not_null1", "n"]]);
    c.batch_execute("CREATE TABLE ex3 (a int, CONSTRAINT ex3_c_not_null CHECK (a > 0))").expect("ex3");
    let e = expect_code(c.batch_execute("ALTER TABLE ex3 ADD COLUMN c int CONSTRAINT ex3_c_not_null NOT NULL"), "42710");
    assert_eq!(message(&e), "constraint \"ex3_c_not_null\" for relation \"ex3\" already exists");

    // Auto names avoid constraint names anywhere in the schema, as ChooseConstraintName does.
    c.batch_execute("CREATE TABLE o1 (a int, CONSTRAINT o2_a_not_null CHECK (a > 0)); CREATE TABLE o2 (a int NOT NULL)")
        .expect("schema-wide");
    assert_eq!(cons(&mut c, "o2"), [["o2_a_not_null1", "n"]]);

    // Long default names are truncated by makeObjectName; suffixing re-truncates both parts.
    c.batch_execute(
        "CREATE TABLE longtbl_abcdefghijabcdefghij (
           longcol_abcdefghijabcdefghijabcdefghijabcdefgh int,
           CONSTRAINT longtbl_abcdefghijabcdefghi_longcol_abcdefghijabcdefgh_not_null CHECK (
             longcol_abcdefghijabcdefghijabcdefghijabcdefgh > 0));
         ALTER TABLE longtbl_abcdefghijabcdefghij ALTER COLUMN longcol_abcdefghijabcdefghijabcdefghijabcdefgh SET NOT NULL",
    )
    .expect("long names");
    assert_eq!(
        cons(&mut c, "longtbl_abcdefghijabcdefghij"),
        [
            ["longtbl_abcdefghijabcdefgh_longcol_abcdefghijabcdefgh_not_null1", "n"],
            ["longtbl_abcdefghijabcdefghi_longcol_abcdefghijabcdefgh_not_null", "c"]
        ]
    );
}

/// Auto-generated NOT NULL names across inheritance, partitions, ADD COLUMN and renames.
#[test]
fn not_null_auto_names_inheritance_partitions_renames() {
    let (_db, mut c) = setup();
    let nn = |c: &mut postgres::Client, tables: &str| {
        rows(
            c,
            &format!(
                "SELECT conrelid::regclass::text, conname::text, contype::text, conislocal::text, coninhcount::text
                 FROM pg_constraint WHERE contype <> 'f' AND conrelid IN ({tables}) ORDER BY 1, 2"
            ),
        )
    };

    // INHERITS: a local unnamed NOT NULL avoids inherited check names.
    c.batch_execute(
        "CREATE TABLE ip2 (a int, CONSTRAINT ic2_a_not_null CHECK (a > 0));
         CREATE TABLE ic2 (a int NOT NULL) INHERITS (ip2);",
    )
    .expect("inherit collision");
    assert_eq!(
        nn(&mut c, "'ip2'::regclass, 'ic2'::regclass"),
        [
            ["ic2", "ic2_a_not_null", "c", "false", "1"],
            ["ic2", "ic2_a_not_null1", "n", "true", "0"],
            ["ip2", "ic2_a_not_null", "c", "true", "0"],
        ]
    );

    // ALTER on a parent considers child constraint names in the schema and propagates its name.
    c.batch_execute(
        "CREATE TABLE pa1 (a int);
         CREATE TABLE pc1 (a int, CONSTRAINT pa1_a_not_null CHECK (a > 0)) INHERITS (pa1);
         ALTER TABLE pa1 ALTER COLUMN a SET NOT NULL;
         CREATE TABLE pa2 (a int);
         CREATE TABLE pc2 (a int, CONSTRAINT pa2_a_not_null CHECK (a > 0)) INHERITS (pa2);
         ALTER TABLE pa2 ADD NOT NULL a;",
    )
    .expect("parent alter not null");
    assert_eq!(
        nn(&mut c, "'pa1'::regclass, 'pc1'::regclass"),
        [
            ["pa1", "pa1_a_not_null1", "n", "true", "0"],
            ["pc1", "pa1_a_not_null", "c", "true", "0"],
            ["pc1", "pa1_a_not_null1", "n", "false", "1"],
        ]
    );
    assert_eq!(
        nn(&mut c, "'pa2'::regclass, 'pc2'::regclass"),
        [
            ["pa2", "pa2_a_not_null1", "n", "true", "0"],
            ["pc2", "pa2_a_not_null", "c", "true", "0"],
            ["pc2", "pa2_a_not_null1", "n", "false", "1"],
        ]
    );

    // ADD COLUMN ... NOT NULL inherits the parent's chosen name.
    c.batch_execute(
        "CREATE TABLE p_l1 (a int);
         CREATE TABLE p_l2 (a int, CONSTRAINT p_l1_b_not_null CHECK (a > 0)) INHERITS (p_l1);
         ALTER TABLE p_l1 ADD COLUMN b int NOT NULL;",
    )
    .expect("inherited add column");
    assert_eq!(
        nn(&mut c, "'p_l1'::regclass, 'p_l2'::regclass"),
        [
            ["p_l1", "p_l1_b_not_null1", "n", "true", "0"],
            ["p_l2", "p_l1_b_not_null", "c", "true", "0"],
            ["p_l2", "p_l1_b_not_null1", "n", "false", "1"],
        ]
    );

    // Partitions: local PARTITION OF NOT NULL, parent ADD NOT NULL, SET NOT NULL and ADD COLUMN.
    c.batch_execute(
        "CREATE TABLE pt2 (a int, CONSTRAINT pt2c_a_not_null CHECK (a > 0)) PARTITION BY LIST (a);
         CREATE TABLE pt2c PARTITION OF pt2 (NOT NULL a) FOR VALUES IN (1);
         CREATE TABLE pz2 (a int) PARTITION BY LIST (a);
         CREATE TABLE pz2c PARTITION OF pz2 (CONSTRAINT pz2_a_not_null CHECK (a > 0)) FOR VALUES IN (1);
         ALTER TABLE pz2 ADD NOT NULL a;
         CREATE TABLE pt5 (a int) PARTITION BY LIST (a);
         CREATE TABLE pt5c PARTITION OF pt5 FOR VALUES IN (1);
         ALTER TABLE pt5c ADD CONSTRAINT pt5c_a_not_null CHECK (a > 0);
         ALTER TABLE pt5c ALTER COLUMN a SET NOT NULL;
         CREATE TABLE p_col (a int) PARTITION BY LIST (a);
         CREATE TABLE p_colc PARTITION OF p_col FOR VALUES IN (1);
         ALTER TABLE p_col ADD COLUMN b int NOT NULL;",
    )
    .expect("partition schemas");
    assert_eq!(
        nn(&mut c, "'pt2'::regclass, 'pt2c'::regclass"),
        [
            ["pt2", "pt2c_a_not_null", "c", "true", "0"],
            ["pt2c", "pt2c_a_not_null", "c", "false", "1"],
            ["pt2c", "pt2c_a_not_null1", "n", "true", "0"],
        ]
    );
    assert_eq!(
        nn(&mut c, "'pz2'::regclass, 'pz2c'::regclass"),
        [
            ["pz2", "pz2_a_not_null1", "n", "true", "0"],
            ["pz2c", "pz2_a_not_null", "c", "true", "0"],
            ["pz2c", "pz2_a_not_null1", "n", "false", "1"],
        ]
    );
    assert_eq!(
        nn(&mut c, "'pt5c'::regclass"),
        [["pt5c", "pt5c_a_not_null", "c", "true", "0"], ["pt5c", "pt5c_a_not_null1", "n", "true", "0"]]
    );
    assert_eq!(
        nn(&mut c, "'p_col'::regclass, 'p_colc'::regclass"),
        [["p_col", "p_col_b_not_null", "n", "true", "0"], ["p_colc", "p_col_b_not_null", "n", "false", "1"],]
    );

    // Renaming a table or column keeps the auto-generated constraint name fixed.
    c.batch_execute(
        "CREATE TABLE r1 (a int NOT NULL);
         ALTER TABLE r1 RENAME TO r1new;
         ALTER TABLE r1new RENAME COLUMN a TO b;
         CREATE TABLE ltc (a int, CONSTRAINT ltc_a_not_null CHECK (a > 0));
         ALTER TABLE ltc ALTER COLUMN a SET NOT NULL;
         ALTER TABLE ltc RENAME TO ltcnew;
         ALTER TABLE ltcnew RENAME COLUMN a TO b;",
    )
    .expect("renames");
    assert_eq!(nn(&mut c, "'r1new'::regclass"), [["r1new", "r1_a_not_null", "n", "true", "0"]]);
    assert_eq!(
        nn(&mut c, "'ltcnew'::regclass"),
        [["ltcnew", "ltc_a_not_null", "c", "true", "0"], ["ltcnew", "ltc_a_not_null1", "n", "true", "0"]]
    );
}

/// A parent's ADD NOT NULL reaches partitions that already have a local NOT NULL exactly once,
/// preserving the local bit and name; dropping the parent constraint leaves a local copy behind.
#[test]
fn partition_local_not_null_add_then_drop() {
    let (_db, mut c) = setup();
    let states = |c: &mut postgres::Client, tables: &str| {
        rows(
            c,
            &format!(
                "SELECT conrelid::regclass::text, conname::text, conislocal::text, coninhcount::text
                 FROM pg_constraint WHERE contype = 'n' AND conrelid IN ({tables}) ORDER BY 1, 2"
            ),
        )
    };
    c.batch_execute(
        "CREATE TABLE mz0 (a int) PARTITION BY LIST (a);
         CREATE TABLE mz1 PARTITION OF mz0 FOR VALUES IN (1);
         ALTER TABLE mz1 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("simple partition schema");
    assert_eq!(states(&mut c, "'mz0'::regclass, 'mz1'::regclass"), [["mz1", "mz1_a_not_null", "true", "0"]]);
    c.batch_execute("ALTER TABLE mz0 ADD NOT NULL a").expect("add to parent");
    assert_eq!(
        states(&mut c, "'mz0'::regclass, 'mz1'::regclass"),
        [["mz0", "mz0_a_not_null", "true", "0"], ["mz1", "mz1_a_not_null", "true", "1"]]
    );
    c.batch_execute("ALTER TABLE mz0 DROP CONSTRAINT mz0_a_not_null").expect("drop on parent");
    assert_eq!(states(&mut c, "'mz0'::regclass, 'mz1'::regclass"), [["mz1", "mz1_a_not_null", "true", "0"]]);

    c.batch_execute(
        "CREATE TABLE ml0 (a int) PARTITION BY LIST (a);
         CREATE TABLE ml1 PARTITION OF ml0 FOR VALUES IN (1) PARTITION BY LIST (a);
         CREATE TABLE ml2 PARTITION OF ml1 FOR VALUES IN (1);
         ALTER TABLE ml2 ALTER COLUMN a SET NOT NULL;
         ALTER TABLE ml1 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("multi-level schema");
    assert_eq!(
        states(&mut c, "'ml0'::regclass, 'ml1'::regclass, 'ml2'::regclass"),
        [["ml1", "ml1_a_not_null", "true", "0"], ["ml2", "ml2_a_not_null", "true", "1"]]
    );
    c.batch_execute("ALTER TABLE ml0 ADD NOT NULL a").expect("add to multi-level parent");
    assert_eq!(
        states(&mut c, "'ml0'::regclass, 'ml1'::regclass, 'ml2'::regclass"),
        [["ml0", "ml0_a_not_null", "true", "0"], ["ml1", "ml1_a_not_null", "true", "1"], ["ml2", "ml2_a_not_null", "true", "1"],]
    );
    c.batch_execute("ALTER TABLE ml0 DROP CONSTRAINT ml0_a_not_null").expect("drop on multi-level parent");
    assert_eq!(
        states(&mut c, "'ml0'::regclass, 'ml1'::regclass, 'ml2'::regclass"),
        [["ml1", "ml1_a_not_null", "true", "0"], ["ml2", "ml2_a_not_null", "true", "1"]]
    );

    // ADD COLUMN ... NOT NULL on a partitioned parent propagates the same name and inheritance.
    c.batch_execute(
        "CREATE TABLE ac0 (a int) PARTITION BY LIST (a);
         CREATE TABLE ac1 PARTITION OF ac0 FOR VALUES IN (1);
         ALTER TABLE ac0 ADD COLUMN b int NOT NULL;",
    )
    .expect("add column not null");
    assert_eq!(
        states(&mut c, "'ac0'::regclass, 'ac1'::regclass"),
        [["ac0", "ac0_b_not_null", "true", "0"], ["ac1", "ac0_b_not_null", "false", "1"]]
    );

    // Parent SET NOT NULL merges into a partition's local copy the same way; regular
    // inheritance children follow the same local-copy rules on ADD NOT NULL and drop.
    c.batch_execute(
        "CREATE TABLE ls0 (a int) PARTITION BY LIST (a);
         CREATE TABLE ls1 PARTITION OF ls0 FOR VALUES IN (1);
         ALTER TABLE ls1 ALTER COLUMN a SET NOT NULL;
         ALTER TABLE ls0 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("partition set not null");
    assert_eq!(
        states(&mut c, "'ls0'::regclass, 'ls1'::regclass"),
        [["ls0", "ls0_a_not_null", "true", "0"], ["ls1", "ls1_a_not_null", "true", "1"]]
    );
    c.batch_execute("ALTER TABLE ls0 DROP CONSTRAINT ls0_a_not_null").expect("drop partition set not null");
    assert_eq!(states(&mut c, "'ls0'::regclass, 'ls1'::regclass"), [["ls1", "ls1_a_not_null", "true", "0"]]);

    c.batch_execute(
        "CREATE TABLE lr0 (a int);
         CREATE TABLE lr1 (a int) INHERITS (lr0);
         ALTER TABLE lr1 ALTER COLUMN a SET NOT NULL;
         ALTER TABLE lr0 ADD NOT NULL a;",
    )
    .expect("regular inheritance local copy");
    assert_eq!(
        states(&mut c, "'lr0'::regclass, 'lr1'::regclass"),
        [["lr0", "lr0_a_not_null", "true", "0"], ["lr1", "lr1_a_not_null", "true", "1"]]
    );
    c.batch_execute("ALTER TABLE lr0 DROP CONSTRAINT lr0_a_not_null").expect("drop regular parent not null");
    assert_eq!(states(&mut c, "'lr0'::regclass, 'lr1'::regclass"), [["lr1", "lr1_a_not_null", "true", "0"]]);
}

/// Redundant ADD CONSTRAINT / SET NOT NULL on an already NOT NULL parent is a no-op for
/// children and partitions; inherited copies are not counted twice.
#[test]
fn redundant_not_null_add_constraint_does_not_double_count() {
    let (_db, mut c) = setup();
    let states = |c: &mut postgres::Client, tables: &str| {
        rows(
            c,
            &format!(
                "SELECT conrelid::regclass::text, conname::text, conislocal::text, coninhcount::text
                 FROM pg_constraint WHERE contype = 'n' AND conrelid IN ({tables}) ORDER BY 1, 2"
            ),
        )
    };

    // Partition created after the parent was already NOT NULL.
    c.batch_execute(
        "CREATE TABLE ry0 (a int NOT NULL) PARTITION BY LIST (a);
         CREATE TABLE ry1 PARTITION OF ry0 FOR VALUES IN (1);",
    )
    .expect("ry schema");
    let ry = [["ry0", "ry0_a_not_null", "true", "0"], ["ry1", "ry0_a_not_null", "false", "1"]];
    assert_eq!(states(&mut c, "'ry0'::regclass, 'ry1'::regclass"), ry);
    c.batch_execute(
        "ALTER TABLE ry0 ADD CONSTRAINT ry0_a_not_null NOT NULL a;
         ALTER TABLE ry0 ADD CONSTRAINT ry0_a_not_null NOT NULL a;
         ALTER TABLE ry0 ADD CONSTRAINT ry0_a_not_null NOT NULL a NOT VALID;
         ALTER TABLE ry0 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("redundant adds");
    assert_eq!(states(&mut c, "'ry0'::regclass, 'ry1'::regclass"), ry);
    let e = expect_code(c.batch_execute("ALTER TABLE ry0 ADD CONSTRAINT zz NOT NULL a"), "55000");
    assert_eq!(message(&e), "cannot create not-null constraint \"zz\" on column \"a\" of table \"ry0\"");
    assert_eq!(states(&mut c, "'ry0'::regclass, 'ry1'::regclass"), ry);

    // Regular inheritance child created after the parent was already NOT NULL.
    c.batch_execute("CREATE TABLE rp0 (a int NOT NULL); CREATE TABLE rc0 () INHERITS (rp0)").expect("rp0");
    let rp = [["rc0", "rp0_a_not_null", "false", "1"], ["rp0", "rp0_a_not_null", "true", "0"]];
    c.batch_execute(
        "ALTER TABLE rp0 ADD CONSTRAINT rp0_a_not_null NOT NULL a;
         ALTER TABLE rp0 ADD CONSTRAINT rp0_a_not_null NOT NULL a;
         ALTER TABLE rp0 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("redundant regular adds");
    assert_eq!(states(&mut c, "'rp0'::regclass, 'rc0'::regclass"), rp);

    // Parent gets a new constraint over a child/partition that already had a local copy;
    // repeating the parent action must not increment it again.
    c.batch_execute(
        "CREATE TABLE rp1 (a int);
         CREATE TABLE rc1 (a int) INHERITS (rp1);
         ALTER TABLE rc1 ALTER COLUMN a SET NOT NULL;
         ALTER TABLE rp1 ADD CONSTRAINT rp1_a_not_null NOT NULL a;
         ALTER TABLE rp1 ADD CONSTRAINT rp1_a_not_null NOT NULL a;
         ALTER TABLE rp1 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("regular local copy");
    assert_eq!(
        states(&mut c, "'rp1'::regclass, 'rc1'::regclass"),
        [["rc1", "rc1_a_not_null", "true", "1"], ["rp1", "rp1_a_not_null", "true", "0"]]
    );

    c.batch_execute(
        "CREATE TABLE pv0 (a int) PARTITION BY LIST (a);
         CREATE TABLE pv1 PARTITION OF pv0 FOR VALUES IN (1);
         ALTER TABLE pv1 ALTER COLUMN a SET NOT NULL;
         ALTER TABLE pv0 ADD CONSTRAINT pv0_a_not_null NOT NULL a;
         ALTER TABLE pv0 ADD CONSTRAINT pv0_a_not_null NOT NULL a;
         ALTER TABLE pv0 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("partition local copy");
    assert_eq!(
        states(&mut c, "'pv0'::regclass, 'pv1'::regclass"),
        [["pv0", "pv0_a_not_null", "true", "0"], ["pv1", "pv1_a_not_null", "true", "1"]]
    );

    // Multi-level partitions created after the parent was NOT NULL.
    c.batch_execute(
        "CREATE TABLE ml0 (a int NOT NULL) PARTITION BY LIST (a);
         CREATE TABLE ml1 PARTITION OF ml0 FOR VALUES IN (1) PARTITION BY LIST (a);
         CREATE TABLE ml2 PARTITION OF ml1 FOR VALUES IN (1);
         ALTER TABLE ml0 ADD CONSTRAINT ml0_a_not_null NOT NULL a;
         ALTER TABLE ml0 ADD CONSTRAINT ml0_a_not_null NOT NULL a;
         ALTER TABLE ml0 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("multi-level inherited");
    assert_eq!(
        states(&mut c, "'ml0'::regclass, 'ml1'::regclass, 'ml2'::regclass"),
        [["ml0", "ml0_a_not_null", "true", "0"], ["ml1", "ml0_a_not_null", "false", "1"], ["ml2", "ml0_a_not_null", "false", "1"],]
    );

    // Multi-level partition with a local copy at the leaf; repeated adds keep leaf count 1.
    c.batch_execute(
        "CREATE TABLE mlz0 (a int) PARTITION BY LIST (a);
         CREATE TABLE mlz1 PARTITION OF mlz0 FOR VALUES IN (1) PARTITION BY LIST (a);
         CREATE TABLE mlz2 PARTITION OF mlz1 FOR VALUES IN (1);
         ALTER TABLE mlz2 ALTER COLUMN a SET NOT NULL;
         ALTER TABLE mlz0 ADD NOT NULL a;
         ALTER TABLE mlz0 ADD NOT NULL a;
         ALTER TABLE mlz0 ALTER COLUMN a SET NOT NULL;",
    )
    .expect("multi-level local copy");
    assert_eq!(
        states(&mut c, "'mlz0'::regclass, 'mlz1'::regclass, 'mlz2'::regclass"),
        [["mlz0", "mlz0_a_not_null", "true", "0"], ["mlz1", "mlz0_a_not_null", "false", "1"], ["mlz2", "mlz2_a_not_null", "true", "1"],]
    );

    // Adding the same constraint on an intermediate child localizes its inherited copy
    // without incrementing its own children.
    c.batch_execute(
        "CREATE TABLE p0 (a int NOT NULL);
         CREATE TABLE p1 () INHERITS (p0);
         CREATE TABLE p2 () INHERITS (p1);
         ALTER TABLE p1 ADD CONSTRAINT p0_a_not_null NOT NULL a;
         CREATE TABLE pp0 (a int NOT NULL) PARTITION BY LIST (a);
         CREATE TABLE pp1 PARTITION OF pp0 FOR VALUES IN (1) PARTITION BY LIST (a);
         CREATE TABLE pp2 PARTITION OF pp1 FOR VALUES IN (1);
         ALTER TABLE pp1 ADD CONSTRAINT pp0_a_not_null NOT NULL a;",
    )
    .expect("intermediate localize");
    assert_eq!(
        states(&mut c, "'p0'::regclass, 'p1'::regclass, 'p2'::regclass"),
        [["p0", "p0_a_not_null", "true", "0"], ["p1", "p0_a_not_null", "true", "1"], ["p2", "p0_a_not_null", "false", "1"],]
    );
    assert_eq!(
        states(&mut c, "'pp0'::regclass, 'pp1'::regclass, 'pp2'::regclass"),
        [["pp0", "pp0_a_not_null", "true", "0"], ["pp1", "pp0_a_not_null", "true", "1"], ["pp2", "pp0_a_not_null", "false", "1"],]
    );

    // ADD COLUMN NOT NULL on a partitioned parent that already has another NOT NULL column.
    c.batch_execute(
        "CREATE TABLE acp (a int NOT NULL) PARTITION BY LIST (a);
         CREATE TABLE acp1 PARTITION OF acp FOR VALUES IN (1);
         ALTER TABLE acp ADD COLUMN b int NOT NULL;",
    )
    .expect("add column not null");
    assert_eq!(
        states(&mut c, "'acp'::regclass, 'acp1'::regclass"),
        [
            ["acp", "acp_a_not_null", "true", "0"],
            ["acp", "acp_b_not_null", "true", "0"],
            ["acp1", "acp_a_not_null", "false", "1"],
            ["acp1", "acp_b_not_null", "false", "1"],
        ]
    );
}

/// VALIDATE CONSTRAINT for NOT NULL constraints: convalidated, deparse, failing validation,
/// ONLY/child/partition propagation and NO INHERIT.
#[test]
fn validate_not_null_constraints() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int); ALTER TABLE t ADD CONSTRAINT x NOT NULL a NOT VALID").expect("add not valid");
    let cons = "SELECT conname::text, convalidated::text, pg_get_constraintdef(oid) FROM pg_constraint
                WHERE conrelid = 't'::regclass AND contype = 'n'";
    assert_eq!(rows(&mut c, cons), [["x", "false", "NOT NULL a NOT VALID"]]);
    assert_eq!(rows(&mut c, "SELECT attnotnull::text FROM pg_attribute WHERE attrelid = 't'::regclass AND attname = 'a'"), [["true"]]);
    c.batch_execute("ALTER TABLE t VALIDATE CONSTRAINT x").expect("validate");
    assert_eq!(rows(&mut c, cons), [["x", "true", "NOT NULL a"]]);
    c.batch_execute("ALTER TABLE t VALIDATE CONSTRAINT x").expect("validate again");
    let e = expect_code(c.batch_execute("ALTER TABLE t VALIDATE CONSTRAINT nope"), "42704");
    assert_eq!(message(&e), "constraint \"nope\" of relation \"t\" does not exist");
    c.batch_execute("ALTER TABLE t DROP CONSTRAINT x; INSERT INTO t VALUES (NULL); ALTER TABLE t ADD CONSTRAINT y NOT NULL a NOT VALID")
        .expect("null row with not valid constraint");
    let e = expect_code(c.batch_execute("ALTER TABLE t VALIDATE CONSTRAINT y"), "23502");
    assert_eq!(message(&e), "column \"a\" of relation \"t\" contains null values");
    assert_eq!(rows(&mut c, cons), [["y", "false", "NOT NULL a NOT VALID"]]);

    // Regular inheritance children: ONLY needs all copies; the parent validates them all.
    c.batch_execute(
        "CREATE TABLE p (a int);
         CREATE TABLE c () INHERITS (p);
         ALTER TABLE p ADD CONSTRAINT pn NOT NULL a NOT VALID",
    )
    .expect("inherit schema");
    let states = "SELECT conrelid::regclass::text, convalidated::text FROM pg_constraint
                  WHERE contype = 'n' AND conrelid IN ('p'::regclass, 'c'::regclass) ORDER BY 1";
    assert_eq!(rows(&mut c, states), [["c", "false"], ["p", "false"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY p VALIDATE CONSTRAINT pn"), "42P16");
    assert_eq!(message(&e), "constraint must be validated on child tables too");
    assert_eq!(rows(&mut c, states), [["c", "false"], ["p", "false"]]);
    c.batch_execute("ALTER TABLE p VALIDATE CONSTRAINT pn").expect("validate parent");
    assert_eq!(rows(&mut c, states), [["c", "true"], ["p", "true"]]);

    // A NO INHERIT NOT NULL constraint has no child copy, so ONLY validation is fine.
    c.batch_execute(
        "CREATE TABLE np (a int);
         CREATE TABLE nc () INHERITS (np);
         ALTER TABLE np ADD CONSTRAINT npn NOT NULL a NO INHERIT NOT VALID",
    )
    .expect("no inherit not valid");
    c.batch_execute("ALTER TABLE ONLY np VALIDATE CONSTRAINT npn").expect("only validate no inherit");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, convalidated::text, connoinherit::text FROM pg_constraint
                      WHERE contype = 'n' AND conrelid IN ('np'::regclass, 'nc'::regclass) ORDER BY 1"
        ),
        [["np", "true", "true"]]
    );

    // Partition copies follow the same rules.
    c.batch_execute(
        "CREATE TABLE pt (a int) PARTITION BY LIST (a);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1);
         ALTER TABLE pt ADD CONSTRAINT ptn NOT NULL a NOT VALID",
    )
    .expect("partition schema");
    let pstates = "SELECT conrelid::regclass::text, convalidated::text FROM pg_constraint
                   WHERE contype = 'n' AND conrelid IN ('pt'::regclass, 'pt1'::regclass) ORDER BY 1";
    assert_eq!(rows(&mut c, pstates), [["pt", "false"], ["pt1", "false"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY pt VALIDATE CONSTRAINT ptn"), "42P16");
    assert_eq!(message(&e), "constraint must be validated on child tables too");
    assert_eq!(rows(&mut c, pstates), [["pt", "false"], ["pt1", "false"]]);
    c.batch_execute("ALTER TABLE pt VALIDATE CONSTRAINT ptn").expect("validate partitioned parent");
    assert_eq!(rows(&mut c, pstates), [["pt", "true"], ["pt1", "true"]]);

    // Inherited NOT NULL copies are matched by column and inheritance, not by the child's
    // local constraint name.
    c.batch_execute(
        "CREATE TABLE lpv (a int);
         CREATE TABLE lcv (a int) INHERITS (lpv);
         ALTER TABLE lcv ADD CONSTRAINT x NOT NULL a NOT VALID;
         ALTER TABLE lpv ADD CONSTRAINT pn NOT NULL a NOT VALID",
    )
    .expect("locally named child copy");
    let lnamed = "SELECT conrelid::regclass::text, conname::text, convalidated::text FROM pg_constraint
                  WHERE contype = 'n' AND conrelid IN ('lpv'::regclass, 'lcv'::regclass) ORDER BY 1";
    assert_eq!(rows(&mut c, lnamed), [["lcv", "x", "false"], ["lpv", "pn", "false"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY lpv VALIDATE CONSTRAINT pn"), "42P16");
    assert_eq!(message(&e), "constraint must be validated on child tables too");
    assert_eq!(rows(&mut c, lnamed), [["lcv", "x", "false"], ["lpv", "pn", "false"]]);
    c.batch_execute("ALTER TABLE lpv VALIDATE CONSTRAINT pn").expect("validate locally named child copy");
    assert_eq!(rows(&mut c, lnamed), [["lcv", "x", "true"], ["lpv", "pn", "true"]]);

    // Partition child with its own NOT NULL name.
    c.batch_execute(
        "CREATE TABLE lpp (a int) PARTITION BY LIST (a);
         CREATE TABLE lpp1 PARTITION OF lpp FOR VALUES IN (1);
         ALTER TABLE lpp1 ADD CONSTRAINT x NOT NULL a NOT VALID;
         ALTER TABLE lpp ADD CONSTRAINT pn NOT NULL a NOT VALID",
    )
    .expect("partition local name");
    let pnamed = "SELECT conrelid::regclass::text, conname::text, convalidated::text FROM pg_constraint
                  WHERE contype = 'n' AND conrelid IN ('lpp'::regclass, 'lpp1'::regclass) ORDER BY 1";
    assert_eq!(rows(&mut c, pnamed), [["lpp", "pn", "false"], ["lpp1", "x", "false"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY lpp VALIDATE CONSTRAINT pn"), "42P16");
    assert_eq!(message(&e), "constraint must be validated on child tables too");
    assert_eq!(rows(&mut c, pnamed), [["lpp", "pn", "false"], ["lpp1", "x", "false"]]);
    c.batch_execute("ALTER TABLE lpp VALIDATE CONSTRAINT pn").expect("validate locally named partition copy");
    assert_eq!(rows(&mut c, pnamed), [["lpp", "pn", "true"], ["lpp1", "x", "true"]]);
}

/// Merging NOT VALID CHECK constraints through CREATE TABLE ... INHERITS, ALTER TABLE INHERIT
/// and ADD CONSTRAINT recursion: Postgres' wording and validation states.
#[test]
fn not_valid_inherited_checks() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int);
         ALTER TABLE p ADD CONSTRAINT k CHECK (a > 0) NOT VALID;
         CREATE TABLE c () INHERITS (p);",
    )
    .expect("create inherits");
    let cons =
        "SELECT conrelid::regclass::text, conname::text, convalidated::text, conislocal::text, coninhcount::text, pg_get_constraintdef(oid)
                FROM pg_constraint WHERE contype = 'c' AND conrelid IN ('p'::regclass, 'c'::regclass) ORDER BY 1, 2";
    // CREATE TABLE ... INHERITS copies a NOT VALID parent check as validated.
    assert_eq!(
        rows(&mut c, cons),
        [["c", "k", "true", "false", "1", "CHECK ((a > 0))"], ["p", "k", "false", "true", "0", "CHECK ((a > 0)) NOT VALID"]]
    );

    c.batch_execute(
        "CREATE TABLE p2 (a int);
         CREATE TABLE c2 () INHERITS (p2);
         ALTER TABLE p2 ADD CONSTRAINT k CHECK (a > 0) NOT VALID;",
    )
    .expect("propagated not valid");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, convalidated::text FROM pg_constraint
                      WHERE conname = 'k' AND conrelid IN ('p2'::regclass, 'c2'::regclass) ORDER BY 1"
        ),
        [["c2", "false"], ["p2", "false"]]
    );
    let e = expect_code(c.batch_execute("ALTER TABLE c2 ADD CONSTRAINT k CHECK (a > 0)"), "42P17");
    assert_eq!(message(&e), "constraint \"k\" conflicts with NOT VALID constraint on relation \"c2\"");
    assert_eq!(
        notices(&db, &mut c, "CREATE TABLE c3 (a int, CONSTRAINT k CHECK (a > 0)) INHERITS (p2)"),
        ["merging column \"a\" with inherited definition", "merging constraint \"k\" with inherited definition"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT convalidated::text, conislocal::text, coninhcount::text FROM pg_constraint WHERE conrelid = 'c3'::regclass AND conname = 'k'"
        ),
        [["true", "true", "1"]]
    );

    // ALTER TABLE ... INHERIT: a NOT VALID child conflicts with a valid parent constraint.
    c.batch_execute(
        "CREATE TABLE ip (a int);
         ALTER TABLE ip ADD CONSTRAINT ic CHECK (a > 0);
         CREATE TABLE ic (a int);
         ALTER TABLE ic ADD CONSTRAINT ic CHECK (a > 0) NOT VALID;",
    )
    .expect("inherit setup");
    let e = expect_code(c.batch_execute("ALTER TABLE ic INHERIT ip"), "42P17");
    assert_eq!(message(&e), "constraint \"ic\" conflicts with NOT VALID constraint on child table \"ic\"");
    // A NOT VALID parent constraint merges with a NOT VALID child copy, staying NOT VALID.
    c.batch_execute(
        "CREATE TABLE np (a int);
         ALTER TABLE np ADD CONSTRAINT nk CHECK (a > 0) NOT VALID;
         CREATE TABLE nc (a int);
         ALTER TABLE nc ADD CONSTRAINT nk CHECK (a > 0) NOT VALID;
         ALTER TABLE nc INHERIT np;",
    )
    .expect("both not valid");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, convalidated::text, conislocal::text, coninhcount::text FROM pg_constraint
                      WHERE conname = 'nk' AND conrelid IN ('np'::regclass, 'nc'::regclass) ORDER BY 1"
        ),
        [["nc", "false", "true", "1"], ["np", "false", "true", "0"]]
    );

    // A valid parent constraint added while a child has a NOT VALID local copy fails.
    c.batch_execute(
        "CREATE TABLE vp (a int);
         CREATE TABLE vc () INHERITS (vp);
         ALTER TABLE vc ADD CONSTRAINT vk CHECK (a > 0) NOT VALID;",
    )
    .expect("valid parent setup");
    let e = expect_code(c.batch_execute("ALTER TABLE vp ADD CONSTRAINT vk CHECK (a > 0)"), "42P17");
    assert_eq!(message(&e), "constraint \"vk\" conflicts with NOT VALID constraint on relation \"vc\"");

    // A partition created after the parent's NOT VALID check gets a validated copy.
    c.batch_execute(
        "CREATE TABLE vpt (x int) PARTITION BY LIST (x);
         ALTER TABLE vpt ADD CONSTRAINT vk CHECK (x > 0) NOT VALID;
         CREATE TABLE vpt1 PARTITION OF vpt FOR VALUES IN (1);",
    )
    .expect("partition not valid");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conrelid::regclass::text, convalidated::text, conislocal::text, coninhcount::text
                      FROM pg_constraint WHERE conname = 'vk' AND conrelid IN ('vpt'::regclass, 'vpt1'::regclass) ORDER BY 1"
        ),
        [["vpt", "false", "true", "0"], ["vpt1", "true", "false", "1"]]
    );

    // Missing check in an ALTER INHERIT child still reports the missing constraint first.
    c.batch_execute("CREATE TABLE mn (a int); ALTER TABLE mn ADD CONSTRAINT mk CHECK (a > 0)").expect("mn");
    c.batch_execute("CREATE TABLE mc (a int)").expect("mc");
    let e = expect_code(c.batch_execute("ALTER TABLE mc INHERIT mn"), "42804");
    assert_eq!(message(&e), "child table is missing constraint \"mk\"");
}

/// A parent `t` with children `a` and `b` (which has a column of its own).
fn merge_schema(c: &mut postgres::Client) {
    c.batch_execute(
        "CREATE TABLE t (k int, v int DEFAULT 1);
         CREATE TABLE a (UNIQUE (k)) INHERITS (t);
         CREATE TABLE b (w int DEFAULT 5) INHERITS (t);
         INSERT INTO t VALUES (1, 1);
         INSERT INTO a VALUES (2, 2), (3, 3);
         INSERT INTO b VALUES (4, 4, 40), (5, 5, 50)",
    )
    .expect("schema");
}

const T_ROWS: &str = "SELECT tableoid::regclass::text, k::text, v::text FROM t ORDER BY k, 1";

#[test]
fn merge_recurses_unless_only() {
    let (_db, mut c) = setup();
    merge_schema(&mut c);
    // Rows of every table match; a source row that matches none goes to the parent.
    let n = c
        .execute(
            "MERGE INTO t USING (VALUES (1, 10), (2, 20), (4, 40), (5, 50), (9, 90)) s (i, n) ON k = i
             WHEN MATCHED AND i = 4 THEN DELETE
             WHEN MATCHED THEN UPDATE SET v = n
             WHEN NOT MATCHED THEN INSERT VALUES (i, n)",
            &[],
        )
        .expect("merge");
    assert_eq!(n, 5);
    assert_eq!(rows(&mut c, T_ROWS), [["t", "1", "10"], ["a", "2", "20"], ["a", "3", "3"], ["b", "5", "50"], ["t", "9", "90"]]);
    // A child's own columns keep their values.
    assert_eq!(rows(&mut c, "SELECT k::text, v::text, w::text FROM b"), [["5", "50", "50"]]);
    // ONLY leaves the children out: the source row matches nothing.
    let n = c
        .execute(
            "MERGE INTO ONLY t USING (VALUES (2)) s (i) ON k = i
             WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES (i, 0)",
            &[],
        )
        .expect("merge only");
    assert_eq!(n, 1);
    assert_eq!(rows(&mut c, "SELECT tableoid::regclass::text FROM t WHERE k = 2 ORDER BY 1"), [["a"], ["t"]]);
    expect_code(c.execute("MERGE INTO t USING (VALUES (5, 1), (5, 2)) s (i, n) ON k = i WHEN MATCHED THEN UPDATE SET v = n", &[]), "21000");
}

#[test]
fn merge_applies_the_rules_of_each_child() {
    let (db, mut c) = setup();
    merge_schema(&mut c);
    c.batch_execute(
        "ALTER TABLE b ADD CONSTRAINT small CHECK (v < 100);
         CREATE TABLE r (k int REFERENCES a (k) ON DELETE CASCADE);
         INSERT INTO r VALUES (2), (3);
         CREATE FUNCTION tell() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN
           RAISE NOTICE '% % %', TG_TABLE_NAME, TG_OP, TG_LEVEL;
           IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
           RETURN NEW;
         END$$;
         CREATE TRIGGER tr BEFORE UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION tell();
         CREATE TRIGGER ts AFTER UPDATE ON t FOR EACH STATEMENT EXECUTE FUNCTION tell();
         CREATE TRIGGER br BEFORE UPDATE OR DELETE ON b FOR EACH ROW EXECUTE FUNCTION tell();
         CREATE TRIGGER bs AFTER UPDATE ON b FOR EACH STATEMENT EXECUTE FUNCTION tell()",
    )
    .expect("rules");
    let update = |k: i32, set: &str| format!("MERGE INTO t USING (VALUES ({k})) s (i) ON k = i WHEN MATCHED THEN UPDATE SET {set}");
    let e = expect_code(c.execute(&update(5, "v = 500"), &[]), "23514");
    assert_eq!(message(&e), "new row for relation \"b\" violates check constraint \"small\"");
    // The parent's columns only, as the statement names the parent.
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("Failing row contains (5, 500)."));
    expect_code(c.execute(&update(2, "k = 3"), &[]), "23505");
    assert_eq!(notices(&db, &mut c, &update(5, "v = 6")), ["b UPDATE ROW", "t UPDATE STATEMENT"]);
    c.execute("MERGE INTO t USING (VALUES (2)) s (i) ON k = i WHEN MATCHED THEN DELETE", &[]).expect("delete");
    assert_eq!(rows(&mut c, "SELECT k::text FROM r"), [["3"]]);
}

#[test]
fn set_default_uses_the_parents_default() {
    let (_db, mut c) = setup();
    merge_schema(&mut c);
    c.batch_execute("ALTER TABLE a ALTER v SET DEFAULT 77; ALTER TABLE b ALTER v DROP DEFAULT").expect("defaults");
    c.batch_execute("UPDATE t SET v = DEFAULT WHERE k < 5; UPDATE t SET (k, v) = (6, DEFAULT) WHERE k = 5").expect("update");
    assert_eq!(rows(&mut c, "SELECT DISTINCT v::text FROM t"), [["1"]]);
    c.batch_execute("UPDATE a SET v = DEFAULT").expect("the child's own");
    assert_eq!(rows(&mut c, "SELECT DISTINCT v::text FROM a"), [["77"]]);
    c.batch_execute(
        "CREATE TABLE pt (k int, v int DEFAULT 1) PARTITION BY LIST (k);
         CREATE TABLE pt1 PARTITION OF pt (v DEFAULT 9) FOR VALUES IN (1);
         INSERT INTO pt VALUES (1, 0);
         UPDATE pt SET v = DEFAULT",
    )
    .expect("partition");
    assert_eq!(rows(&mut c, "SELECT v::text FROM pt"), [["1"]]);
}

#[test]
fn views_over_a_parent_write_its_children() {
    let (_db, mut c) = setup();
    merge_schema(&mut c);
    c.batch_execute(
        "CREATE VIEW tv AS SELECT * FROM t WHERE k > 1;
         CREATE VIEW tvv AS SELECT k, v FROM tv;
         CREATE VIEW own AS SELECT * FROM ONLY t;
         CREATE VIEW checked AS SELECT * FROM t WHERE k > 1 WITH CHECK OPTION",
    )
    .expect("views");
    let mut updated = rows(&mut c, "UPDATE tv SET v = v + 1 RETURNING k::text, v::text");
    updated.sort();
    assert_eq!(updated, [["2", "3"], ["3", "4"], ["4", "5"], ["5", "6"]]);
    // ONLY before the view changes nothing; ONLY inside it does.
    assert_eq!(c.execute("UPDATE ONLY tvv SET v = 0 WHERE k = 4", &[]).expect("update only"), 1);
    assert_eq!(c.execute("UPDATE own SET v = 8", &[]).expect("own"), 1);
    assert_eq!(c.execute("DELETE FROM tvv WHERE k IN (1, 2)", &[]).expect("delete"), 1);
    assert_eq!(rows(&mut c, T_ROWS), [["t", "1", "8"], ["a", "3", "4"], ["b", "4", "0"], ["b", "5", "6"]]);
    expect_code(c.execute("UPDATE checked SET k = 0 WHERE k = 5", &[]), "44000");
}

#[test]
fn copy_to_reads_only_the_parent() {
    use std::io::Read;
    let (_db, mut c) = setup();
    merge_schema(&mut c);
    let mut out = String::new();
    c.copy_out("COPY t TO STDOUT").expect("copy").read_to_string(&mut out).expect("read");
    assert_eq!(out, "1\t1\n");
}

#[test]
fn where_current_of_a_parent() {
    let (_db, mut c) = setup();
    merge_schema(&mut c);
    for lock in ["", " FOR UPDATE"] {
        c.batch_execute(&format!("BEGIN; DECLARE cur CURSOR FOR SELECT * FROM t{lock}; MOVE 4 FROM cur")).expect("cursor");
        // The row is `b`'s; the other tables of the tree have none.
        assert_eq!(c.execute("UPDATE a SET v = 0 WHERE CURRENT OF cur", &[]).expect("a"), 0);
        assert_eq!(
            rows(&mut c, "UPDATE t SET v = 44 WHERE CURRENT OF cur RETURNING tableoid::regclass::text, k::text, v::text"),
            [["b", "4", "44"]]
        );
        c.batch_execute("ROLLBACK").expect("rollback");
    }
    c.batch_execute("BEGIN; DECLARE cur CURSOR FOR SELECT * FROM ONLY t; MOVE 1 FROM cur").expect("cursor");
    let e = expect_code(c.execute("UPDATE b SET v = 0 WHERE CURRENT OF cur", &[]), "24000");
    assert_eq!(message(&e), "cursor \"cur\" is not a simply updatable scan of table \"b\"");
}

#[test]
fn child_rows_convert_to_the_parents_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int, b text);
         CREATE TABLE c (x int, b text, a int);
         ALTER TABLE c INHERIT p;
         CREATE TABLE g (y int) INHERITS (c);
         INSERT INTO c VALUES (9, 'c', 1);
         INSERT INTO g VALUES (8, 'g', 2, 7);
         CREATE FUNCTION a_of(p) RETURNS int LANGUAGE sql AS 'SELECT $1.a';
         CREATE TABLE holder (v p);
         INSERT INTO holder SELECT g FROM g",
    )
    .expect("schema");
    // By column name, whatever the order in the child.
    assert_eq!(rows(&mut c, "SELECT (c::p)::text FROM ONLY c"), [["(1,c)"]]);
    assert_eq!(rows(&mut c, "SELECT a_of(g)::text, (v).b FROM g, holder"), [["2", "g"]]);
    assert_eq!(rows(&mut c, "SELECT (NULL::c::p IS NULL)::text"), [["true"]]);
    expect_code(c.simple_query("SELECT p::c FROM p"), "42846");
}

/// Tables whose row types convert to another: partitions of `p`, one with its columns in another order and one a level
/// down, and `o`, a table of the type `ct`.
const CONVERTING_ROWS: &str = "CREATE TABLE p (a int, b text) PARTITION BY LIST (a);
     CREATE TABLE r PARTITION OF p FOR VALUES IN (1);
     CREATE TABLE q (b text, a int);
     ALTER TABLE p ATTACH PARTITION q FOR VALUES IN (2);
     CREATE TABLE s PARTITION OF p FOR VALUES IN (3) PARTITION BY LIST (a);
     CREATE TABLE s3 PARTITION OF s FOR VALUES IN (3);
     CREATE TYPE ct AS (a int, b text);
     CREATE TABLE o OF ct;
     CREATE TABLE t (vp p, vr r, vq q, vs s3, vo o, vc ct);
     INSERT INTO t VALUES (ROW(1, 'r'), ROW(1, 'r'), ROW('q', 2), ROW(3, 's'), ROW(5, 'o'), ROW(5, 'o'))";

#[test]
fn rows_of_partitions_and_typed_tables_convert() {
    let (_db, mut c) = setup();
    c.batch_execute(CONVERTING_ROWS).expect("schema");
    assert_eq!(
        rows(&mut c, "SELECT (vr::p)::text, (vq::p)::text, (vs::p)::text, (vs::s)::text, (vo::ct)::text, (vq::p).b FROM t"),
        [["(1,r)", "(2,q)", "(3,s)", "(3,s)", "(5,o)", "q"]]
    );
    c.batch_execute(
        "CREATE DOMAIN dp AS p; CREATE DOMAIN dq AS q; CREATE DOMAIN dc AS ct; CREATE DOMAIN d_o AS o; CREATE TABLE oc () INHERITS (o);
         CREATE FUNCTION fp(p) RETURNS text LANGUAGE sql AS 'SELECT $1.b';
         CREATE FUNCTION fc(ct) RETURNS text LANGUAGE sql AS 'SELECT $1.b'",
    )
    .expect("schema");
    assert_eq!(rows(&mut c, "SELECT fp(vq), fc(vo), (ROW('d', 4)::dq::p)::text FROM t"), [["q", "o", "(4,d)"]]);
    // Not back, nor between siblings, arrays or to a domain, and a child of a typed table is not of its type.
    for (sql, message_) in [
        ("SELECT vp::r FROM t", "cannot cast type p to r"),
        ("SELECT vr::q FROM t", "cannot cast type r to q"),
        ("SELECT vc::o FROM t", "cannot cast type ct to o"),
        ("SELECT NULL::q[]::p[]", "cannot cast type q[] to p[]"),
        ("SELECT NULL::o[]::ct[]", "cannot cast type o[] to ct[]"),
        ("SELECT NULL::dq[]::p[]", "cannot cast type dq[] to p[]"),
        ("SELECT NULL::d_o[]::ct[]", "cannot cast type d_o[] to ct[]"),
        ("SELECT NULL::o[]::dc[]", "cannot cast type o[] to dc[]"),
        ("SELECT vr::dp FROM t", "cannot cast type r to dp"),
        ("SELECT vo::dc FROM t", "cannot cast type o to dc"),
        ("SELECT NULL::oc::ct", "cannot cast type oc to ct"),
    ] {
        assert_eq!(message(&expect_code(c.simple_query(sql), "42846")), message_, "{sql}");
    }
    c.batch_execute("CREATE TABLE d (x dp)").expect("table");
    expect_code(c.simple_query("INSERT INTO d SELECT vr FROM t"), "42804");
    assert_eq!(rows(&mut c, "SELECT (NULL::d_o[]::o[] IS NULL)::text, (NULL::o[]::d_o[] IS NULL)::text"), [["true", "true"]]);
    // Only while the table is a partition, or of the type.
    c.batch_execute("ALTER TABLE p DETACH PARTITION r; ALTER TABLE o NOT OF").expect("alter");
    expect_code(c.simple_query("SELECT vr::p FROM t"), "42846");
    expect_code(c.simple_query("SELECT vo::ct FROM t"), "42846");
}

#[test]
fn a_column_changes_to_the_row_type_its_values_convert_to() {
    let (_db, mut c) = setup();
    c.batch_execute(CONVERTING_ROWS).expect("schema");
    c.batch_execute(
        "ALTER TABLE t ALTER COLUMN vr TYPE p USING vr::p;
         ALTER TABLE t ALTER COLUMN vq TYPE p;
         ALTER TABLE t ALTER COLUMN vo TYPE ct;
         INSERT INTO t (vp, vc) SELECT s3, o FROM (VALUES (ROW('n', 7)::q)) v(s3), (VALUES (ROW(8, 'm')::o)) w(o)",
    )
    .expect("alter and insert");
    assert_eq!(
        rows(&mut c, "SELECT vp::text, vr::text, vq::text, vo::text, vc::text FROM t WHERE vr IS NOT NULL"),
        [["(1,r)", "(1,r)", "(2,q)", "(5,o)", "(5,o)"]]
    );
    assert_eq!(rows(&mut c, "SELECT vp::text, vc::text FROM t WHERE vr IS NULL"), [["(7,n)", "(8,m)"]]);
}

#[test]
fn row_types_meet_at_the_parents() {
    let (_db, mut c) = setup();
    c.batch_execute(CONVERTING_ROWS).expect("schema");
    assert_eq!(
        rows(&mut c, "SELECT COALESCE(vq, vp)::text, pg_typeof(COALESCE(vr, vq, vp))::text, ARRAY[vo, vc]::text FROM t"),
        [["(2,q)", "p", "{\"(5,o)\",\"(5,o)\"}"]]
    );
    assert_eq!(rows(&mut c, "SELECT (CASE WHEN a_p.a > 0 THEN vq ELSE vp END)::text FROM t, (SELECT 1 AS a) a_p"), [["(2,q)"]]);
    assert_eq!(rows(&mut c, "SELECT x::text FROM (SELECT vq FROM t UNION ALL SELECT vp FROM t) u(x) ORDER BY 1"), [["(1,r)"], ["(2,q)"]]);
    // Compared as they are, not as rows of the parent.
    assert_eq!(rows(&mut c, "SELECT (vp IN (vr))::text, (vp IN (vr, vs))::text FROM t"), [["true", "true"]]);
    // The constants of a list convert to the type they have in common with the probe, the probe itself does not.
    c.batch_execute(
        "CREATE TABLE i (a int, b int) PARTITION BY LIST (a);
         CREATE TABLE j (b int, a int);
         ALTER TABLE i ATTACH PARTITION j FOR VALUES IN (2);
         CREATE DOMAIN dj AS j;
         CREATE TABLE l (vi i, vj j, vd dj);
         INSERT INTO l VALUES (ROW(2, 1), ROW(1, 2), ROW(1, 2))",
    )
    .expect("schema");
    for (condition, found) in [
        ("vj IN (ROW(2, 1)::i, ROW(9, 9)::i)", "false"),
        ("vj NOT IN (ROW(2, 1)::i, ROW(9, 9)::i)", "true"),
        ("vj IN (ROW(1, 2)::i, ROW(9, 9)::i)", "true"),
        ("vj IN (vi, ROW(2, 1)::i, ROW(9, 9)::i)", "false"),
        ("vj IN (ROW(1, 2)::j, ROW(9, 9)::i)", "false"),
        ("vd IN (ROW(2, 1)::i, ROW(9, 9)::i)", "false"),
        ("vi IN (ROW(1, 2)::j, ROW(9, 9)::j)", "true"),
        ("ROW(2, 1)::i IN (ROW(1, 2)::j, ROW(9, 9)::j)", "true"),
    ] {
        assert_eq!(rows(&mut c, &format!("SELECT ({condition})::text FROM l")), [[found]], "{condition}");
    }
    for (sql, message_) in [
        ("SELECT COALESCE(vr, vq) FROM t", "COALESCE could not convert type q to r"),
        ("SELECT CASE WHEN true THEN vr ELSE vq END FROM t", "CASE/WHEN could not convert type r to q"),
        ("SELECT CASE WHEN true THEN vp ELSE vo END FROM t", "CASE/WHEN could not convert type p to o"),
        ("SELECT vr FROM t UNION SELECT vq FROM t", "UNION could not convert type q to r"),
    ] {
        assert_eq!(message(&expect_code(c.simple_query(sql), "42846")), message_, "{sql}");
    }
}

#[test]
fn functions_return_the_rows_of_a_child() {
    let (_db, mut c) = setup();
    c.batch_execute(CONVERTING_ROWS).expect("schema");
    c.batch_execute(
        "CREATE FUNCTION one() RETURNS p LANGUAGE sql AS 'SELECT vq FROM t';
         CREATE FUNCTION typed() RETURNS ct LANGUAGE sql AS 'SELECT vo FROM t';
         CREATE FUNCTION many() RETURNS SETOF p LANGUAGE sql AS 'SELECT vq FROM t';
         CREATE FUNCTION outs(OUT x p, OUT y ct) LANGUAGE sql AS 'SELECT vq, vo FROM t'",
    )
    .expect("functions");
    assert_eq!(rows(&mut c, "SELECT one()::text, typed()::text"), [["(2,q)", "(5,o)"]]);
    assert_eq!(rows(&mut c, "SELECT a::text, b FROM many()"), [["2", "q"]]);
    assert_eq!(rows(&mut c, "SELECT x::text, y::text FROM outs()"), [["(2,q)", "(5,o)"]]);
    let e = expect_code(c.batch_execute("CREATE FUNCTION back() RETURNS q LANGUAGE sql AS 'SELECT vp FROM t'"), "42P13");
    assert_eq!(message(&e), "return type mismatch in function declared to return q");
}

#[test]
fn generated_columns_must_agree() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE plain (a int, b int);
         CREATE TABLE gen (a int, b int GENERATED ALWAYS AS (a + 1) STORED);
         CREATE TABLE gen2 (a int, b int GENERATED ALWAYS AS (a + 2) STORED);
         CREATE TABLE own (b int GENERATED ALWAYS AS (a + 3) STORED) INHERITS (gen, gen2)",
    )
    .expect("schema");
    for (sql, code, text) in [
        ("CREATE TABLE x (b int DEFAULT 1) INHERITS (gen)", "42611", "column \"b\" inherits from generated column but specifies default"),
        (
            "CREATE TABLE x (b int GENERATED ALWAYS AS IDENTITY) INHERITS (gen)",
            "42611",
            "column \"b\" inherits from generated column but specifies identity",
        ),
        (
            "CREATE TABLE x (b int GENERATED ALWAYS AS (a) STORED) INHERITS (plain)",
            "42611",
            "child column \"b\" specifies generation expression",
        ),
        ("CREATE TABLE x () INHERITS (gen, gen2)", "42611", "column \"b\" inherits conflicting generation expressions"),
        ("CREATE TABLE x () INHERITS (gen, plain)", "42804", "inherited column \"b\" has a generation conflict"),
        ("ALTER TABLE plain INHERIT gen", "42804", "column \"b\" in child table must be a generated column"),
        ("ALTER TABLE gen INHERIT plain", "42804", "column \"b\" in child table must not be a generated column"),
        ("CREATE TABLE x (c int) INHERITS (plain) PARTITION BY LIST (c)", "42P17", "cannot create partitioned table as inheritance child"),
    ] {
        let e = expect_code(c.batch_execute(sql), code);
        assert_eq!(message(&e), text, "{sql}");
    }
}

#[test]
fn drop_expression_recurses() {
    let (_db, mut c) = setup();
    for (schema, child) in [
        ("CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a + 1) STORED); CREATE TABLE g1 () INHERITS (g)", "g1"),
        (
            "CREATE TABLE h (a int, b int GENERATED ALWAYS AS (a + 1) STORED) PARTITION BY LIST (a);
             CREATE TABLE h1 PARTITION OF h FOR VALUES IN (1)",
            "h1",
        ),
    ] {
        let parent = &child[..1];
        c.batch_execute(schema).expect("schema");
        let e = expect_code(c.batch_execute(&format!("ALTER TABLE ONLY {parent} ALTER b DROP EXPRESSION")), "0A000");
        assert_eq!(message(&e), "ALTER TABLE / DROP EXPRESSION must be applied to child tables too");
        let e = expect_code(c.batch_execute(&format!("ALTER TABLE {child} ALTER b DROP EXPRESSION")), "42P16");
        assert_eq!(message(&e), "cannot drop generation expression from inherited column");
        c.batch_execute(&format!("ALTER TABLE {parent} ALTER b DROP EXPRESSION; INSERT INTO {child} VALUES (1, 100)")).expect("drop");
        assert_eq!(rows(&mut c, &format!("SELECT b::text FROM {parent}")), [["100"]]);
    }
}

#[test]
fn add_column_merges_once() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int);
         CREATE TABLE c (d int, t text) INHERITS (p);
         ALTER TABLE p ADD COLUMN IF NOT EXISTS d int",
    )
    .expect("schema");
    let again = ["column \"d\" of relation \"p\" already exists, skipping"];
    assert_eq!(notices(&db, &mut c, "ALTER TABLE p ADD COLUMN IF NOT EXISTS d int"), again);
    assert_eq!(notices(&db, &mut c, "ALTER TABLE ONLY p ADD COLUMN IF NOT EXISTS d int"), again);
    let inherited = "SELECT attinhcount::text, attislocal::text FROM pg_attribute WHERE attrelid = 'c'::regclass AND attname = 'd'";
    assert_eq!(rows(&mut c, inherited), [["1", "true"]]);
    let e = expect_code(c.batch_execute("ALTER TABLE p ADD COLUMN t text COLLATE \"C\""), "42P21");
    assert_eq!(message(&e), "child table \"c\" has different collation for column \"t\"");
}

#[test]
fn only_column_attributes_stay_on_the_parent() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int, b text);
         CREATE TABLE c () INHERITS (p);
         ALTER TABLE p ALTER b SET STATISTICS 5;
         ALTER TABLE ONLY p ALTER b SET STATISTICS 7;
         ALTER TABLE ONLY p ALTER b SET STORAGE EXTERNAL",
    )
    .expect("schema");
    let attrs = "SELECT attrelid::regclass::text, attstattarget::text, attstorage::text FROM pg_attribute
        WHERE attname = 'b' AND attrelid IN ('p'::regclass, 'c'::regclass) ORDER BY 1";
    assert_eq!(rows(&mut c, attrs), [["c", "5", "x"], ["p", "7", "e"]]);
}

/// The names of the constraints `z`, `k` and what they were renamed to, by table.
fn constraint_names(c: &mut postgres::Client) -> Vec<String> {
    let sql = "SELECT conrelid::regclass::text || ' ' || string_agg(conname, ' ' ORDER BY contype) FROM pg_constraint
        WHERE connamespace = 'public'::regnamespace GROUP BY conrelid ORDER BY conrelid::regclass::text";
    rows(c, sql).concat()
}

#[test]
fn rename_constraint_refuses_a_child_with_another_parent() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (x int CONSTRAINT z NOT NULL CONSTRAINT k CHECK (x > 0));
         CREATE TABLE b (x int CONSTRAINT z NOT NULL CONSTRAINT k CHECK (x > 0));
         CREATE TABLE ab () INHERITS (a, b)",
    )
    .expect("schema");
    for con in ["z", "k"] {
        let e = expect_code(c.batch_execute(&format!("ALTER TABLE a RENAME CONSTRAINT {con} TO other")), "42P16");
        assert_eq!(message(&e), format!("cannot rename inherited constraint \"{con}\""));
    }
    assert_eq!(constraint_names(&mut c), ["a k z", "ab k z", "b k z"]);
}

#[test]
fn rename_constraint_reaches_a_child_with_two_parents_in_the_tree_once() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (x int CONSTRAINT z NOT NULL CONSTRAINT k CHECK (x > 0));
         CREATE TABLE l () INHERITS (t);
         CREATE TABLE r () INHERITS (t);
         CREATE TABLE lr () INHERITS (l, r);
         ALTER TABLE t RENAME CONSTRAINT z TO z2;
         ALTER TABLE t RENAME CONSTRAINT k TO k2",
    )
    .expect("rename");
    assert_eq!(constraint_names(&mut c), ["l k2 z2", "lr k2 z2", "r k2 z2", "t k2 z2"]);
}

#[test]
fn rename_not_null_constraint_of_a_partitioned_table() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int NOT NULL) PARTITION BY RANGE (id);
         CREATE TABLE c PARTITION OF p FOR VALUES FROM (1) TO (10);
         ALTER TABLE p RENAME CONSTRAINT p_id_not_null TO id_required",
    )
    .expect("rename");
    assert_eq!(constraint_names(&mut c), ["c id_required", "p id_required"]);
    c.batch_execute(
        "CREATE TABLE d (id int CONSTRAINT own NOT NULL);
         ALTER TABLE p ATTACH PARTITION d FOR VALUES FROM (10) TO (20)",
    )
    .expect("attach");
    let e = expect_code(c.batch_execute("ALTER TABLE p RENAME CONSTRAINT id_required TO again"), "42704");
    assert_eq!(message(&e), "constraint \"id_required\" for table \"d\" does not exist");
    assert_eq!(constraint_names(&mut c), ["c id_required", "d own", "p id_required"]);
}

#[test]
fn add_column_not_null_reaches_children_that_have_the_column() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int); CREATE TABLE own (x int NOT NULL) INHERITS (p); CREATE TABLE nullable (x int) INHERITS (p);
         ALTER TABLE p ADD COLUMN x int NOT NULL",
    )
    .expect("merge");
    let constraints = "SELECT conrelid::regclass::text, conname::text, conislocal::text, coninhcount::text FROM pg_constraint
        WHERE contype = 'n' AND conrelid IN ('p'::regclass, 'own'::regclass, 'nullable'::regclass) ORDER BY 1";
    assert_eq!(
        rows(&mut c, constraints),
        [["nullable", "p_x_not_null", "false", "1"], ["own", "own_x_not_null", "true", "1"], ["p", "p_x_not_null", "true", "0"]]
    );
    let e = expect_code(c.batch_execute("INSERT INTO nullable VALUES (1, NULL)"), "23502");
    assert_eq!(message(&e), "null value in column \"x\" of relation \"nullable\" violates not-null constraint");

    // The child's rows are checked, and its constraint must be one that can merge.
    c.batch_execute(
        "INSERT INTO nullable VALUES (1, 1); ALTER TABLE nullable ADD COLUMN y int; ALTER TABLE own ADD COLUMN z int NOT NULL NO INHERIT",
    )
    .expect("children");
    let e = expect_code(c.batch_execute("ALTER TABLE p ADD COLUMN y int NOT NULL DEFAULT 1"), "23502");
    assert_eq!(message(&e), "column \"y\" of relation \"nullable\" contains null values");
    let e = expect_code(c.batch_execute("ALTER TABLE p ADD COLUMN z int NOT NULL DEFAULT 1"), "55000");
    assert_eq!(message(&e), "cannot change NO INHERIT status of NOT NULL constraint \"own_z_not_null\" on relation \"own\"");
}
