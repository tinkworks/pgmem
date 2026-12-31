use crate::support::{expect_code, message, setup, texts};

const RECT_AREA: &str = "CREATE TABLE rect (
    id     int PRIMARY KEY,
    width  int NOT NULL,
    height int NOT NULL,
    area   int GENERATED ALWAYS AS (width * height) STORED
)";

const RECT_SQ: &str = "CREATE TABLE rect (
    id    int PRIMARY KEY,
    side  int NOT NULL,
    sq    int GENERATED ALWAYS AS (side * side) STORED
)";

#[test]
fn generated_computed_on_insert() {
    let (_db, mut c) = setup();
    c.batch_execute(RECT_AREA).expect("create");
    c.execute("INSERT INTO rect (id, width, height) VALUES (1, 4, 5)", &[]).expect("insert");
    let area: i32 = c.query_one("SELECT area FROM rect WHERE id = 1", &[]).expect("select").get(0);
    assert_eq!(area, 20);
}

#[test]
fn generated_recomputed_on_update() {
    let (_db, mut c) = setup();
    c.batch_execute(RECT_AREA).expect("create");
    c.execute("INSERT INTO rect (id, width, height) VALUES (1, 2, 3)", &[]).expect("insert");
    c.execute("UPDATE rect SET width = 7 WHERE id = 1", &[]).expect("update");
    let area: i32 = c.query_one("SELECT area FROM rect WHERE id = 1", &[]).expect("select").get(0);
    assert_eq!(area, 21);
}

#[test]
fn generated_rejects_explicit_insert() {
    let (_db, mut c) = setup();
    c.batch_execute(RECT_SQ).expect("create");
    let e = expect_code(c.execute("INSERT INTO rect (id, side, sq) VALUES (1, 4, 99)", &[]), "428C9");
    assert_eq!(message(&e), r#"cannot insert a non-DEFAULT value into column "sq""#);
}

#[test]
fn generated_rejects_explicit_update() {
    let (_db, mut c) = setup();
    c.batch_execute(RECT_SQ).expect("create");
    c.execute("INSERT INTO rect (id, side) VALUES (1, 4)", &[]).expect("insert");
    let e = expect_code(c.execute("UPDATE rect SET sq = 100 WHERE id = 1", &[]), "428C9");
    assert_eq!(message(&e), r#"column "sq" can only be updated to DEFAULT"#);
}

/// Inserting DEFAULT for a generated column (as migration tools may emit) is accepted.
#[test]
fn generated_accepts_default_marker() {
    let (_db, mut c) = setup();
    c.batch_execute(RECT_SQ).expect("create");
    c.execute("INSERT INTO rect (id, side, sq) VALUES (1, 5, DEFAULT)", &[]).expect("insert");
    let sq: i32 = c.query_one("SELECT sq FROM rect WHERE id = 1", &[]).expect("select").get(0);
    assert_eq!(sq, 25);
}

#[test]
fn generated_text_concat() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE people (
           id        int PRIMARY KEY,
           first     text NOT NULL,
           last      text NOT NULL,
           full_name text GENERATED ALWAYS AS (first || ' ' || last) STORED
         )",
    )
    .expect("create");
    c.execute("INSERT INTO people (id, first, last) VALUES (1, 'Ada', 'Lovelace')", &[]).expect("insert");
    let name: String = c.query_one("SELECT full_name FROM people WHERE id = 1", &[]).expect("select").get(0);
    assert_eq!(name, "Ada Lovelace");
}

#[test]
fn generated_kinds_and_virtual_semantics() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE g (
           a int,
           v int GENERATED ALWAYS AS (a + 1) VIRTUAL,
           d int GENERATED ALWAYS AS (a + 2),
           s int GENERATED ALWAYS AS (a + 3) STORED,
           n int GENERATED ALWAYS AS (a * 2) VIRTUAL NOT NULL)",
    )
    .expect("create");
    let atts = texts(
        &mut c,
        "SELECT attname::text, attgenerated::text FROM pg_attribute
         WHERE attrelid = 'g'::regclass AND attnum > 0 ORDER BY attnum",
    );
    assert_eq!(
        atts,
        vec![
            vec![Some("a".into()), Some("".into())],
            vec![Some("v".into()), Some("v".into())],
            vec![Some("d".into()), Some("v".into())],
            vec![Some("s".into()), Some("s".into())],
            vec![Some("n".into()), Some("v".into())],
        ]
    );
    assert_eq!(
        texts(
            &mut c,
            "SELECT column_name::text, is_generated::text, generation_expression::text
             FROM information_schema.columns WHERE table_name = 'g' ORDER BY ordinal_position",
        ),
        vec![
            vec![Some("a".into()), Some("NEVER".into()), None],
            vec![Some("v".into()), Some("ALWAYS".into()), Some("(a + 1)".into())],
            vec![Some("d".into()), Some("ALWAYS".into()), Some("(a + 2)".into())],
            vec![Some("s".into()), Some("ALWAYS".into()), Some("(a + 3)".into())],
            vec![Some("n".into()), Some("ALWAYS".into()), Some("(a * 2)".into())],
        ]
    );
    c.batch_execute("INSERT INTO g (a) VALUES (1)").expect("insert");
    assert_eq!(
        texts(&mut c, "SELECT a::text, v::text, d::text, s::text, n::text FROM g"),
        vec![vec![Some("1".into()), Some("2".into()), Some("3".into()), Some("4".into()), Some("2".into()),]]
    );
    c.batch_execute("UPDATE g SET a = 4").expect("update");
    assert_eq!(
        texts(&mut c, "SELECT a::text, v::text, d::text, s::text, n::text FROM g"),
        vec![vec![Some("4".into()), Some("5".into()), Some("6".into()), Some("7".into()), Some("8".into()),]]
    );
    let e = expect_code(c.batch_execute("UPDATE g SET v = 9"), "428C9");
    assert_eq!(message(&e), "column \"v\" can only be updated to DEFAULT");
    let e = expect_code(c.batch_execute("INSERT INTO g (a) VALUES (NULL)"), "23502");
    assert_eq!(message(&e), "null value in column \"n\" of relation \"g\" violates not-null constraint");
    // ADD COLUMN, SET EXPRESSION and DROP EXPRESSION keep or use the virtual kind.
    c.batch_execute(
        "ALTER TABLE g ADD COLUMN x int GENERATED ALWAYS AS (a + 10);
         ALTER TABLE g ALTER COLUMN x SET EXPRESSION AS (a + 20)",
    )
    .expect("alter virtual");
    assert_eq!(
        texts(&mut c, "SELECT attname::text, attgenerated::text FROM pg_attribute WHERE attrelid = 'g'::regclass AND attname = 'x'"),
        vec![vec![Some("x".into()), Some("v".into())]]
    );
    assert_eq!(texts(&mut c, "SELECT x::text FROM g"), vec![vec![Some("24".into())]]);
    let e = expect_code(c.batch_execute("ALTER TABLE g ALTER COLUMN x DROP EXPRESSION"), "0A000");
    assert_eq!(message(&e), "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("Column \"x\" of relation \"g\" is a virtual generated column."));
    c.batch_execute("ALTER TABLE g ALTER COLUMN s DROP EXPRESSION").expect("drop stored expression");
    assert_eq!(
        texts(&mut c, "SELECT attgenerated::text FROM pg_attribute WHERE attrelid = 'g'::regclass AND attname = 's'"),
        vec![vec![Some("".into())]]
    );
    // Indexes and key constraints cannot use virtual generated columns.
    let e = expect_code(c.batch_execute("CREATE INDEX g_v ON g (v)"), "0A000");
    assert_eq!(message(&e), "indexes on virtual generated columns are not supported");
    let e = expect_code(c.batch_execute("CREATE INDEX g_a_v ON g (a) WHERE v > 0"), "0A000");
    assert_eq!(message(&e), "indexes on virtual generated columns are not supported");
    let e = expect_code(c.batch_execute("CREATE TABLE gu (a int, v int GENERATED ALWAYS AS (a + 1) VIRTUAL, UNIQUE (v))"), "0A000");
    assert_eq!(message(&e), "unique constraints on virtual generated columns are not supported");
    let e = expect_code(c.batch_execute("CREATE TABLE gp (a int, v int GENERATED ALWAYS AS (a + 1) VIRTUAL, PRIMARY KEY (v))"), "0A000");
    assert_eq!(message(&e), "primary keys on virtual generated columns are not supported");
}

#[test]
fn virtual_columns_evaluate_on_read_and_reject_unsupported_alters() {
    let (_db, mut c) = setup();
    // ADD COLUMN does not evaluate existing rows; the error is deferred to reading the column.
    c.batch_execute("CREATE TABLE z (a int); INSERT INTO z VALUES (0)").expect("setup z");
    c.batch_execute("ALTER TABLE z ADD COLUMN v int GENERATED ALWAYS AS (10 / a) VIRTUAL").expect("add virtual");
    assert_eq!(texts(&mut c, "SELECT a FROM z"), vec![vec![Some("0".into())]]);
    let e = expect_code(c.batch_execute("SELECT v FROM z"), "22012");
    assert_eq!(message(&e), "division by zero");
    let e = expect_code(c.batch_execute("SELECT * FROM z"), "22012");
    assert_eq!(message(&e), "division by zero");
    c.batch_execute("UPDATE z SET a = 0").expect("update base");
    c.batch_execute("DELETE FROM z").expect("delete");
    // A valid virtual column reads from the current base values.
    c.batch_execute(
        "CREATE TABLE r (a int); INSERT INTO r VALUES (2);
         ALTER TABLE r ADD COLUMN v int GENERATED ALWAYS AS (10 / a) VIRTUAL",
    )
    .expect("setup r");
    assert_eq!(texts(&mut c, "SELECT v FROM r"), vec![vec![Some("5".into())]]);
    c.batch_execute("UPDATE r SET a = 5").expect("update r");
    assert_eq!(texts(&mut c, "SELECT v FROM r"), vec![vec![Some("2".into())]]);
    // SET EXPRESSION on a nullable virtual column is deferred too.
    c.batch_execute(
        "CREATE TABLE se (a int); INSERT INTO se VALUES (0);
         ALTER TABLE se ADD COLUMN v int GENERATED ALWAYS AS (10 / a) VIRTUAL;
         ALTER TABLE se ALTER COLUMN v SET EXPRESSION AS (10 / (a + 1))",
    )
    .expect("set expression");
    assert_eq!(texts(&mut c, "SELECT v FROM se"), vec![vec![Some("10".into())]]);
    c.batch_execute("ALTER TABLE se ALTER COLUMN v SET EXPRESSION AS (10 / a)").expect("set bad expression");
    assert_eq!(texts(&mut c, "SELECT a FROM se"), vec![vec![Some("0".into())]]);
    let e = expect_code(c.batch_execute("SELECT v FROM se"), "22012");
    assert_eq!(message(&e), "division by zero");
    // NOT NULL and CHECK constraints resolve virtual values when rows are written or added.
    c.batch_execute("CREATE TABLE badnn (a int); INSERT INTO badnn VALUES (0)").expect("setup badnn");
    let e = expect_code(c.batch_execute("ALTER TABLE badnn ADD COLUMN v int GENERATED ALWAYS AS (10 / a) VIRTUAL NOT NULL"), "22012");
    assert_eq!(message(&e), "division by zero");
    c.batch_execute("CREATE TABLE ck (a int, v int GENERATED ALWAYS AS (10 / a) VIRTUAL, CHECK (v > 0))").expect("check table");
    let e = expect_code(c.batch_execute("INSERT INTO ck (a) VALUES (0)"), "22012");
    assert_eq!(message(&e), "division by zero");
    c.batch_execute("INSERT INTO ck (a) VALUES (2)").expect("insert check");
    let e = expect_code(c.batch_execute("UPDATE ck SET a = 0"), "22012");
    assert_eq!(message(&e), "division by zero");
    c.batch_execute("CREATE TABLE nn (a int, v int GENERATED ALWAYS AS (10 / a) VIRTUAL NOT NULL); INSERT INTO nn (a) VALUES (2)")
        .expect("nn");
    let e = expect_code(c.batch_execute("UPDATE nn SET a = 0"), "22012");
    assert_eq!(message(&e), "division by zero");
    let e = expect_code(c.batch_execute("ALTER TABLE nn ALTER COLUMN v SET EXPRESSION AS (10 / (a - a))"), "22012");
    assert_eq!(message(&e), "division by zero");
    c.batch_execute(
        "CREATE TABLE sn (a int, v int GENERATED ALWAYS AS (CASE WHEN a = 0 THEN NULL ELSE 10 / a END) VIRTUAL); INSERT INTO sn VALUES (0)",
    )
    .expect("sn");
    let e = expect_code(c.batch_execute("ALTER TABLE sn ALTER COLUMN v SET NOT NULL"), "23502");
    assert_eq!(message(&e), "column \"v\" of relation \"sn\" contains null values");
    c.batch_execute("CREATE TABLE sn2 (a int, v int GENERATED ALWAYS AS (10 / (a - a)) VIRTUAL); INSERT INTO sn2 VALUES (2)").expect("sn2");
    let e = expect_code(c.batch_execute("ALTER TABLE sn2 ALTER COLUMN v SET NOT NULL"), "22012");
    assert_eq!(message(&e), "division by zero");
    // A virtual column's type can change; USING is rejected for generated columns.
    c.batch_execute(
        "CREATE TABLE vt (a int, v int GENERATED ALWAYS AS (a + 1) VIRTUAL);
         INSERT INTO vt (a) VALUES (1);
         CREATE TABLE j (k int);
         INSERT INTO j VALUES (1);
         CREATE VIEW vv AS SELECT * FROM vt",
    )
    .expect("vt");
    assert_eq!(texts(&mut c, "SELECT vt.v, j.k FROM vt JOIN j ON j.k = 1"), vec![vec![Some("2".into()), Some("1".into())]]);
    assert_eq!(texts(&mut c, "SELECT (vt).v FROM vt"), vec![vec![Some("2".into())]]);
    assert_eq!(texts(&mut c, "SELECT v FROM vv"), vec![vec![Some("2".into())]]);
    let e = expect_code(c.batch_execute("ALTER TABLE vt ALTER COLUMN v TYPE bigint USING v::bigint"), "42611");
    assert_eq!(message(&e), "cannot specify USING when altering type of generated column");
    c.batch_execute("DROP VIEW vv; ALTER TABLE vt ALTER COLUMN v TYPE bigint").expect("alter virtual type");
    assert_eq!(texts(&mut c, "SELECT v::text, pg_typeof(v)::text FROM vt"), vec![vec![Some("2".into()), Some("bigint".into())]]);
    // Statistics cannot be altered on a virtual column.
    let e = expect_code(c.batch_execute("ALTER TABLE r ALTER COLUMN v SET STATISTICS 100"), "0A000");
    assert_eq!(message(&e), "cannot alter statistics on virtual generated column \"v\"");
    let e = expect_code(c.batch_execute("ALTER TABLE r ALTER COLUMN v SET STATISTICS -2"), "22023");
    assert_eq!(message(&e), "statistics target -2 is too low");
    // Foreign keys and exclusion constraints reject virtual columns.
    c.batch_execute("CREATE TABLE fp (a int PRIMARY KEY)").expect("parent");
    let e = expect_code(
        c.batch_execute("CREATE TABLE fc (x int, y int GENERATED ALWAYS AS (x * 2) VIRTUAL, FOREIGN KEY (y) REFERENCES fp(a))"),
        "0A000",
    );
    assert_eq!(message(&e), "foreign key constraints on virtual generated columns are not supported");
    c.batch_execute("CREATE TABLE fc2 (x int, y int GENERATED ALWAYS AS (x * 2) VIRTUAL)").expect("fc2");
    let e = expect_code(c.batch_execute("ALTER TABLE fc2 ADD CONSTRAINT fc2_fk FOREIGN KEY (y) REFERENCES fp(a)"), "0A000");
    assert_eq!(message(&e), "foreign key constraints on virtual generated columns are not supported");
    let e = expect_code(
        c.batch_execute("CREATE TABLE ex (a int, v int GENERATED ALWAYS AS (a * 2) VIRTUAL, EXCLUDE USING btree (v WITH =))"),
        "0A000",
    );
    assert_eq!(message(&e), "unique constraints on virtual generated columns are not supported");
    let e = expect_code(c.batch_execute("ALTER TABLE fc2 ADD CONSTRAINT fc2_ex EXCLUDE USING btree (y WITH =)"), "0A000");
    assert_eq!(message(&e), "unique constraints on virtual generated columns are not supported");
    let e = expect_code(c.batch_execute("CREATE INDEX r_a_inc ON r (a) INCLUDE (v)"), "0A000");
    assert_eq!(message(&e), "indexes on virtual generated columns are not supported");
}

#[test]
fn virtual_qualified_expressions_and_join_using() {
    let (_db, mut c) = setup();
    // Qualified generation expressions are stored unqualified, so aliases, whole-row
    // references, table/column renames and deparse all work.
    c.batch_execute("CREATE TABLE qv (a int, v int GENERATED ALWAYS AS (qv.a + 1) VIRTUAL); INSERT INTO qv (a) VALUES (1)").expect("qv");
    assert_eq!(
        texts(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'qv'::regclass"),
        vec![vec![Some("(a + 1)".into())]]
    );
    assert_eq!(texts(&mut c, "SELECT x.v FROM qv x"), vec![vec![Some("2".into())]]);
    assert_eq!(texts(&mut c, "SELECT (x).v FROM qv x"), vec![vec![Some("2".into())]]);
    c.batch_execute("ALTER TABLE qv RENAME TO qv2").expect("rename table");
    assert_eq!(texts(&mut c, "SELECT v FROM qv2"), vec![vec![Some("2".into())]]);
    assert_eq!(
        texts(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'qv2'::regclass"),
        vec![vec![Some("(a + 1)".into())]]
    );
    c.batch_execute("ALTER TABLE qv2 RENAME COLUMN a TO b").expect("rename column");
    assert_eq!(texts(&mut c, "SELECT x.v FROM qv2 x"), vec![vec![Some("2".into())]]);
    assert_eq!(
        texts(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'qv2'::regclass"),
        vec![vec![Some("(b + 1)".into())]]
    );
    // USING / NATURAL joins compare and merge the computed values, not stored placeholders.
    c.batch_execute(
        "CREATE TABLE vj (a int, v int GENERATED ALWAYS AS (a + 1) VIRTUAL, b text);
         CREATE TABLE jj (v int, c text);
         INSERT INTO vj (a, b) VALUES (1, 'x');
         INSERT INTO jj VALUES (2, 'y')",
    )
    .expect("using tables");
    assert_eq!(texts(&mut c, "SELECT v FROM vj JOIN jj USING (v)"), vec![vec![Some("2".into())]]);
    assert_eq!(
        texts(&mut c, "SELECT * FROM vj JOIN jj USING (v)"),
        vec![vec![Some("2".into()), Some("1".into()), Some("x".into()), Some("y".into())]]
    );
    assert_eq!(texts(&mut c, "SELECT v FROM vj NATURAL JOIN jj"), vec![vec![Some("2".into())]]);
    assert_eq!(
        texts(&mut c, "SELECT * FROM vj NATURAL JOIN jj"),
        vec![vec![Some("2".into()), Some("1".into()), Some("x".into()), Some("y".into())]]
    );
    c.batch_execute(
        "CREATE TABLE v1 (a int, v int GENERATED ALWAYS AS (a + 1) VIRTUAL);
         CREATE TABLE v2 (b int, v int GENERATED ALWAYS AS (b + 1) VIRTUAL);
         INSERT INTO v1 (a) VALUES (1);
         INSERT INTO v2 (b) VALUES (1);
         CREATE TABLE va (a int, v int GENERATED ALWAYS AS (a + 1) VIRTUAL);
         CREATE TABLE ja (b int, v int);
         INSERT INTO va (a) VALUES (1);
         INSERT INTO ja VALUES (1, 2)",
    )
    .expect("more join tables");
    assert_eq!(texts(&mut c, "SELECT v FROM v1 JOIN v2 USING (v)"), vec![vec![Some("2".into())]]);
    assert_eq!(texts(&mut c, "SELECT * FROM v1 JOIN v2 USING (v)"), vec![vec![Some("2".into()), Some("1".into()), Some("1".into())]]);
    assert_eq!(texts(&mut c, "SELECT v FROM va LEFT JOIN ja USING (v)"), vec![vec![Some("2".into())]]);
    assert_eq!(
        texts(&mut c, "SELECT * FROM va FULL JOIN ja USING (v) ORDER BY v"),
        vec![vec![Some("2".into()), Some("1".into()), Some("1".into())]]
    );
}

#[test]
fn virtual_generated_type_change_errors_like_postgres() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE vb (a int, v int GENERATED ALWAYS AS (a + 1) VIRTUAL)").expect("vb");
    let e = expect_code(c.batch_execute("ALTER TABLE vb ALTER COLUMN v TYPE boolean"), "42804");
    assert_eq!(message(&e), "generation expression for column \"v\" cannot be cast automatically to type boolean");
    c.batch_execute("ALTER TABLE vb ALTER COLUMN v TYPE bigint").expect("bigint");
}

/// The corpus has the messages (`ddl/set_expression_checks.slt`): this is the rows, which a refused change leaves
/// alone, and the DETAIL.
#[test]
fn set_expression_checks_new_values() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE parent (id int PRIMARY KEY); INSERT INTO parent VALUES (1), (2);
         CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a) STORED CHECK (b > 0) REFERENCES parent);
         CREATE UNIQUE INDEX g_expr ON g ((b + 1), lower('X'));
         INSERT INTO g VALUES (1), (2)",
    )
    .expect("tables");
    let rows = |c: &mut postgres::Client| texts(c, "SELECT a::text, b::text FROM g ORDER BY a");
    let before = rows(&mut c);
    for (expr, code, detail) in [
        ("-a", "23514", None),
        ("a / a", "23505", Some("Key ((b + 1), lower('X'::text))=(2, x) is duplicated.")),
        ("a + 7", "23503", Some("Key (b)=(8) is not present in table \"parent\".")),
    ] {
        let e = expect_code(c.batch_execute(&format!("ALTER TABLE g ALTER COLUMN b SET EXPRESSION AS ({expr})")), code);
        assert_eq!(e.as_db_error().and_then(|e| e.detail()), detail, "{expr}");
        assert_eq!(rows(&mut c), before, "{expr}");
    }
    c.batch_execute("ALTER TABLE g ALTER COLUMN b SET EXPRESSION AS (3 - a)").expect("valid values");
    assert_eq!(texts(&mut c, "SELECT b::text FROM g ORDER BY a"), vec![vec![Some("2".into())], vec![Some("1".into())]]);
}
