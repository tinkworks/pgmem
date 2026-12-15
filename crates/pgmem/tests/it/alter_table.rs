use crate::support::{RawConn, TestDb, expect_code, message, setup, texts};
use postgres::Client;

fn alter_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, name text NOT NULL); INSERT INTO t (id, name) VALUES (1, 'a'), (2, 'b');")
        .expect("setup");
    (db, c)
}

#[test]
fn alter_table_add_column_nullable() {
    let (_db, mut c) = alter_setup();
    c.batch_execute("ALTER TABLE t ADD COLUMN note text").expect("ALTER ADD");
    let rows = c.query("SELECT id, name, note FROM t ORDER BY id", &[]).expect("select");
    let got: Vec<(i32, String, Option<String>)> = rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
    assert_eq!(got, vec![(1, "a".to_owned(), None), (2, "b".to_owned(), None)]);
    // The new column is writable.
    c.execute("UPDATE t SET note = 'hi' WHERE id = 1", &[]).expect("UPDATE");
    let note: Option<String> = c.query_one("SELECT note FROM t WHERE id = 1", &[]).expect("select after update").get(0);
    assert_eq!(note.as_deref(), Some("hi"));
}

#[test]
fn alter_table_add_column_not_null_on_empty() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE empty_t (id int PRIMARY KEY)").expect("CREATE");
    c.batch_execute("ALTER TABLE empty_t ADD COLUMN flag bool NOT NULL").expect("ALTER ADD NOT NULL");
    c.execute("INSERT INTO empty_t (id, flag) VALUES (1, true)", &[]).expect("INSERT");
}

#[test]
fn alter_table_add_column_not_null_on_non_empty() {
    let (_db, mut c) = alter_setup();
    expect_code(c.batch_execute("ALTER TABLE t ADD COLUMN flag bool NOT NULL"), "23502");
}

#[test]
fn alter_table_add_column_duplicate() {
    let (_db, mut c) = alter_setup();
    expect_code(c.batch_execute("ALTER TABLE t ADD COLUMN name text"), "42701");
}

#[test]
fn alter_table_add_column_if_not_exists() {
    let (_db, mut c) = alter_setup();
    c.batch_execute("ALTER TABLE t ADD COLUMN IF NOT EXISTS extra int").expect("ALTER ADD IF NOT EXISTS");
}

#[test]
fn alter_table_drop_column() {
    let (_db, mut c) = alter_setup();
    c.batch_execute("ALTER TABLE t DROP COLUMN name").expect("ALTER DROP");
    expect_code(c.query("SELECT name FROM t", &[]), "42703");
    let n: i64 = c.query_one("SELECT count(*) FROM t", &[]).expect("count").get(0);
    assert_eq!(n, 2);
    let id: i32 = c.query_one("SELECT id FROM t WHERE id = 1", &[]).expect("select id").get(0);
    assert_eq!(id, 1);
}

#[test]
fn alter_table_drop_column_if_exists_missing() {
    let (_db, mut c) = alter_setup();
    c.batch_execute("ALTER TABLE t DROP COLUMN IF EXISTS missing").expect("DROP IF EXISTS missing");
    expect_code(c.batch_execute("ALTER TABLE t DROP COLUMN missing"), "42703");
}

#[test]
fn alter_table_drop_column_cascade() {
    let (_db, mut c) = alter_setup();
    c.batch_execute("ALTER TABLE t DROP COLUMN name CASCADE").expect("DROP CASCADE");
}

fn index_names(c: &mut Client, table: &str) -> Vec<String> {
    let sql = format!("SELECT indexrelid::regclass::text FROM pg_index WHERE indrelid = '{table}'::regclass ORDER BY 1");
    texts(c, &sql).into_iter().map(|r| r[0].clone().expect("index name")).collect()
}

fn constraint_names(c: &mut Client, table: &str) -> Vec<String> {
    let sql = format!("SELECT conname::text FROM pg_constraint WHERE conrelid = '{table}'::regclass ORDER BY 1");
    texts(c, &sql).into_iter().map(|r| r[0].clone().expect("constraint name")).collect()
}

// Postgres drops every index that reads a dropped column: key column, key expression,
// partial-index predicate or INCLUDE column (#249).
#[test]
fn alter_table_drop_column_drops_indexes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int, b int, c int, d text, e int);
         CREATE INDEX t_ab ON t (a, b);
         CREATE INDEX t_expr ON t ((a + c));
         CREATE INDEX t_lower ON t (lower(d));
         CREATE INDEX t_part ON t (a) WHERE e > 0;
         CREATE INDEX t_incl ON t (a) INCLUDE (e);
         CREATE INDEX t_a ON t (a);",
    )
    .expect("setup");
    c.batch_execute("ALTER TABLE t DROP COLUMN b").expect("drop b");
    assert_eq!(texts(&mut c, "SELECT to_regclass('t_ab')::text"), vec![vec![None]]);
    c.batch_execute("ALTER TABLE t DROP COLUMN c").expect("drop c");
    assert_eq!(texts(&mut c, "SELECT to_regclass('t_expr')::text"), vec![vec![None]]);
    c.batch_execute("ALTER TABLE t DROP COLUMN d").expect("drop d");
    assert_eq!(texts(&mut c, "SELECT to_regclass('t_lower')::text"), vec![vec![None]]);
    c.batch_execute("ALTER TABLE t DROP COLUMN e").expect("drop e");
    assert_eq!(index_names(&mut c, "t"), vec!["t_a"]);
    // The name is free again.
    c.batch_execute("CREATE INDEX t_ab ON t (a)").expect("reuse name");
}

// A primary key or unique constraint over a dropped column goes with its index, even when
// it spans other columns; constraints not using the column stay and are still enforced.
#[test]
fn alter_table_drop_column_drops_key_constraints() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE u (a int, b int, c int, PRIMARY KEY (a, b), UNIQUE (c, a), CONSTRAINT u_c_key2 UNIQUE (c));
         CREATE UNIQUE INDEX u_uidx ON u (b, c);",
    )
    .expect("setup");
    c.batch_execute("ALTER TABLE u DROP COLUMN b").expect("drop b");
    assert_eq!(constraint_names(&mut c, "u"), vec!["u_a_not_null", "u_c_a_key", "u_c_key2"]);
    assert_eq!(index_names(&mut c, "u"), vec!["u_c_a_key", "u_c_key2"]);
    // The primary key's NOT NULL on the surviving column stays.
    assert_eq!(
        texts(&mut c, "SELECT attnotnull::text FROM pg_attribute WHERE attrelid = 'u'::regclass AND attname = 'a'"),
        vec![vec![Some("true".to_owned())]]
    );
    expect_code(c.batch_execute("INSERT INTO u VALUES (1, 1), (1, 1)"), "23505");
    c.batch_execute("ALTER TABLE u DROP COLUMN c").expect("drop c");
    assert_eq!(constraint_names(&mut c, "u"), vec!["u_a_not_null"]);
    assert!(index_names(&mut c, "u").is_empty());
    c.batch_execute("INSERT INTO u VALUES (1), (1)").expect("no unique left");
}

// A unique index mixing a plain column and an expression goes when either is dropped, and
// stops being enforced.
#[test]
fn alter_table_drop_column_drops_unique_expression_index() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE m (a int, b text, c int);
         CREATE UNIQUE INDEX m_mixed ON m (a, lower(b));
         CREATE UNIQUE INDEX m_mixed2 ON m (lower(b), c);
         CREATE TABLE x (a int, b int, EXCLUDE USING btree (b WITH =));",
    )
    .expect("setup");
    c.batch_execute("ALTER TABLE m DROP COLUMN c").expect("drop c");
    assert_eq!(index_names(&mut c, "m"), vec!["m_mixed"]);
    c.batch_execute("ALTER TABLE m DROP COLUMN b").expect("drop b");
    assert!(index_names(&mut c, "m").is_empty());
    c.batch_execute("INSERT INTO m VALUES (1), (1)").expect("no unique left");
    c.batch_execute("ALTER TABLE x DROP COLUMN b").expect("drop b");
    assert!(constraint_names(&mut c, "x").is_empty());
    assert!(index_names(&mut c, "x").is_empty());
}

// On a partitioned table the partitions' indexes go too, with their pg_inherits links.
#[test]
fn alter_table_drop_column_drops_partitioned_indexes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE pt (a int, b int, c int) PARTITION BY RANGE (a);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
         CREATE INDEX pt_bc ON pt ((b + c));
         CREATE INDEX pt_a ON pt (a) WHERE c > 0;
         CREATE INDEX pt_ab ON pt (a, b);",
    )
    .expect("setup");
    c.batch_execute("ALTER TABLE pt DROP COLUMN c").expect("drop c");
    assert_eq!(index_names(&mut c, "pt"), vec!["pt_ab"]);
    assert_eq!(index_names(&mut c, "pt1"), vec!["pt1_a_b_idx"]);
    let links = texts(
        &mut c,
        "SELECT inhrelid::regclass::text, inhparent::regclass::text FROM pg_inherits \
         WHERE inhparent IN (SELECT indexrelid FROM pg_index WHERE indrelid = 'pt'::regclass) ORDER BY 1",
    );
    assert_eq!(links, vec![vec![Some("pt1_a_b_idx".to_owned()), Some("pt_ab".to_owned())]]);
}

fn regclass(c: &mut Client, name: &str) -> Option<String> {
    texts(c, &format!("SELECT to_regclass('{name}')::text"))[0][0].clone()
}

// A sequence OWNED BY a column goes with the column, as with DROP TABLE: serial, identity and
// ALTER SEQUENCE ... OWNED BY alike; a sequence owned by another column stays (#203).
#[test]
fn alter_table_drop_column_drops_owned_sequences() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id serial, g int GENERATED ALWAYS AS IDENTITY, o int, x int);
         CREATE SEQUENCE o_seq OWNED BY t.o;
         CREATE SEQUENCE x_seq OWNED BY t.x;
         CREATE SEQUENCE free_seq;",
    )
    .expect("setup");
    c.batch_execute("ALTER TABLE t DROP COLUMN id").expect("drop serial");
    assert_eq!(regclass(&mut c, "t_id_seq"), None);
    c.batch_execute("ALTER TABLE t DROP COLUMN g").expect("drop identity");
    assert_eq!(regclass(&mut c, "t_g_seq"), None);
    c.batch_execute("ALTER TABLE t DROP COLUMN o").expect("drop owner");
    assert_eq!(regclass(&mut c, "o_seq"), None);
    assert_eq!(regclass(&mut c, "x_seq").as_deref(), Some("x_seq"));
    assert_eq!(regclass(&mut c, "free_seq").as_deref(), Some("free_seq"));
    // The name is free again: a new serial column gets a fresh sequence.
    c.batch_execute("ALTER TABLE t DROP COLUMN IF EXISTS id, ADD COLUMN id serial").expect("re-add");
    assert_eq!(
        texts(&mut c, "SELECT pg_get_serial_sequence('t', 'id'), nextval('t_id_seq')::text"),
        vec![vec![Some("public.t_id_seq".to_owned()), Some("1".to_owned())]]
    );
    // Two serial columns dropped in one statement.
    c.batch_execute("CREATE TABLE two (a serial, b serial, c int); ALTER TABLE two DROP COLUMN a, DROP COLUMN b").expect("two");
    assert_eq!((regclass(&mut c, "two_a_seq"), regclass(&mut c, "two_b_seq")), (None, None));
}

// Defaults of other columns drawing from the sequence block the drop without CASCADE; with
// CASCADE the defaults go too.
#[test]
fn alter_table_drop_column_owned_sequence_dependents() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id serial, y int DEFAULT nextval('t_id_seq'));
         CREATE TABLE u (z int DEFAULT nextval('t_id_seq'), w int DEFAULT nextval('t_id_seq'));",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("ALTER TABLE t DROP COLUMN id"), "2BP01");
    assert_eq!(message(&e), "cannot drop column id of table t because other objects depend on it");
    assert_eq!(
        e.as_db_error().and_then(|d| d.detail()),
        Some(
            "default value for column y of table t depends on sequence t_id_seq\n\
             default value for column z of table u depends on sequence t_id_seq\n\
             default value for column w of table u depends on sequence t_id_seq"
        )
    );
    // The failed statement changed nothing.
    assert_eq!(regclass(&mut c, "t_id_seq").as_deref(), Some("t_id_seq"));
    c.batch_execute("INSERT INTO t DEFAULT VALUES").expect("column still there");
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("ALTER TABLE t DROP COLUMN id CASCADE");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(
        r.notices,
        ["drop cascades to 3 other objects\ndrop cascades to default value for column y of table t\n\
             drop cascades to default value for column z of table u\ndrop cascades to default value for column w of table u"]
    );
    assert_eq!(regclass(&mut c, "t_id_seq"), None);
    assert_eq!(
        texts(
            &mut c,
            "SELECT attrelid::regclass::text, attname::text, atthasdef::text FROM pg_attribute WHERE attrelid IN ('t'::regclass, 'u'::regclass) AND attnum > 0 AND NOT attisdropped ORDER BY 1, attnum"
        ),
        vec![
            vec![Some("t".to_owned()), Some("y".to_owned()), Some("false".to_owned())],
            vec![Some("u".to_owned()), Some("z".to_owned()), Some("false".to_owned())],
            vec![Some("u".to_owned()), Some("w".to_owned()), Some("false".to_owned())],
        ]
    );
}

// The sequence comes back on ROLLBACK, with its state; a failed DROP COLUMN inside a
// transaction (rolled back to a savepoint) leaves both in place.
#[test]
fn alter_table_drop_column_owned_sequence_rollback() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id serial, x int); INSERT INTO t (x) VALUES (1)").expect("setup");
    c.batch_execute("BEGIN; ALTER TABLE t DROP COLUMN id").expect("drop");
    assert_eq!(regclass(&mut c, "t_id_seq"), None);
    c.batch_execute("ROLLBACK").expect("rollback");
    assert_eq!(regclass(&mut c, "t_id_seq").as_deref(), Some("t_id_seq"));
    c.batch_execute("INSERT INTO t (x) VALUES (2)").expect("insert");
    assert_eq!(texts(&mut c, "SELECT max(id)::text FROM t"), vec![vec![Some("2".to_owned())]]);
    c.batch_execute("CREATE TABLE u (z int DEFAULT nextval('t_id_seq')); BEGIN; SAVEPOINT s").expect("savepoint");
    expect_code(c.batch_execute("ALTER TABLE t DROP COLUMN id"), "2BP01");
    c.batch_execute("ROLLBACK TO s").expect("rollback to");
    assert_eq!(regclass(&mut c, "t_id_seq").as_deref(), Some("t_id_seq"));
    c.batch_execute("ALTER TABLE t DROP COLUMN id CASCADE").expect("cascade");
    assert_eq!(regclass(&mut c, "t_id_seq"), None);
    c.batch_execute("COMMIT").expect("commit");
    assert_eq!(regclass(&mut c, "t_id_seq"), None);
}

// Inheritance children and partitions: the drop recurses, so a child's inherited serial
// default does not block it, and a sequence owned by a child's dropped column goes too. A
// child's own (merged) column keeps it: its default then blocks the drop.
#[test]
fn alter_table_drop_column_owned_sequence_children() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id serial, k int, x int);
         CREATE TABLE c () INHERITS (p);
         CREATE SEQUENCE c_seq OWNED BY c.k;",
    )
    .expect("inheritance");
    c.batch_execute("ALTER TABLE p DROP COLUMN id, DROP COLUMN k").expect("drop");
    assert_eq!((regclass(&mut c, "p_id_seq"), regclass(&mut c, "c_seq")), (None, None));
    assert_eq!(
        texts(&mut c, "SELECT count(*)::text FROM pg_attribute WHERE attrelid = 'c'::regclass AND attname IN ('id', 'k')"),
        vec![vec![Some("0".to_owned())]]
    );
    c.batch_execute(
        "CREATE TABLE q (id int, x int);
         CREATE SEQUENCE q_seq OWNED BY q.id;
         CREATE TABLE qc (id int DEFAULT nextval('q_seq')) INHERITS (q);",
    )
    .expect("merged");
    let e = expect_code(c.batch_execute("ALTER TABLE q DROP COLUMN id"), "2BP01");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("default value for column id of table qc depends on sequence q_seq"));
    c.batch_execute("ALTER TABLE q DROP COLUMN id CASCADE").expect("cascade");
    assert_eq!(regclass(&mut c, "q_seq"), None);
    c.batch_execute(
        "CREATE TABLE pt (id serial, g int GENERATED BY DEFAULT AS IDENTITY, x int) PARTITION BY RANGE (x);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
         ALTER TABLE pt DROP COLUMN id, DROP COLUMN g;",
    )
    .expect("partitioned");
    assert_eq!((regclass(&mut c, "pt_id_seq"), regclass(&mut c, "pt_g_seq")), (None, None));
}

#[test]
fn alter_table_rename_column() {
    let (_db, mut c) = alter_setup();
    c.batch_execute("ALTER TABLE t RENAME COLUMN name TO label").expect("ALTER RENAME");
    let label: String = c.query_one("SELECT label FROM t WHERE id = 1", &[]).expect("select label").get(0);
    assert_eq!(label, "a");
    expect_code(c.query("SELECT name FROM t", &[]), "42703");
}

#[test]
fn alter_table_rename_column_conflict() {
    let (_db, mut c) = alter_setup();
    expect_code(c.batch_execute("ALTER TABLE t RENAME COLUMN name TO id"), "42701");
}

// RENAME COLUMN keeps sequences OWNED BY the column attached to it: serial, identity,
// ALTER SEQUENCE ... OWNED BY, and inherited / partitioned tables' recursed columns (#306).
#[test]
fn alter_table_rename_column_updates_owned_sequences() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE users (id serial PRIMARY KEY, name text);
         CREATE TABLE ident (id int GENERATED ALWAYS AS IDENTITY, name text);
         CREATE TABLE owner_t (k int, v int);
         CREATE SEQUENCE k_seq OWNED BY owner_t.k;
         CREATE TABLE p (id serial, k int);
         CREATE TABLE c () INHERITS (p);
         CREATE SEQUENCE c_k_seq OWNED BY c.k;
         CREATE TABLE pt (id serial, g int GENERATED BY DEFAULT AS IDENTITY, x int) PARTITION BY RANGE (x);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
         ALTER TABLE users RENAME COLUMN id TO user_id;
         ALTER TABLE ident RENAME COLUMN id TO user_id;
         ALTER TABLE owner_t RENAME COLUMN k TO kk;
         ALTER TABLE p RENAME COLUMN id TO pid;
         ALTER TABLE p RENAME COLUMN k TO kk;
         ALTER TABLE pt RENAME COLUMN id TO pid;
         ALTER TABLE pt RENAME COLUMN g TO gg;",
    )
    .expect("setup and rename");
    let got: Vec<Vec<String>> = texts(
        &mut c,
        "SELECT c.relname, t.relname, a.attname, d.deptype
         FROM pg_depend d
         JOIN pg_class c ON c.oid = d.objid
         JOIN pg_class t ON t.oid = d.refobjid
         JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid
         WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
           AND c.relkind = 'S'
           AND t.relname IN ('users', 'ident', 'owner_t', 'p', 'c', 'pt')
         ORDER BY c.relname",
    )
    .into_iter()
    .map(|r| r.into_iter().map(Option::unwrap_or_default).collect())
    .collect();
    assert_eq!(
        got,
        [
            ["c_k_seq", "c", "kk", "a"],
            ["ident_id_seq", "ident", "user_id", "i"],
            ["k_seq", "owner_t", "kk", "a"],
            ["p_id_seq", "p", "pid", "a"],
            ["pt_g_seq", "pt", "gg", "i"],
            ["pt_id_seq", "pt", "pid", "a"],
            ["users_id_seq", "users", "user_id", "a"],
        ]
    );
    assert_eq!(
        texts(
            &mut c,
            "SELECT pg_get_serial_sequence('users', 'user_id'),
                    pg_get_serial_sequence('ident', 'user_id'),
                    pg_get_serial_sequence('owner_t', 'kk'),
                    pg_get_serial_sequence('p', 'pid'),
                    pg_get_serial_sequence('c', 'kk'),
                    pg_get_serial_sequence('pt', 'pid'),
                    pg_get_serial_sequence('pt', 'gg')"
        ),
        [[
            Some("public.users_id_seq".to_owned()),
            Some("public.ident_id_seq".to_owned()),
            Some("public.k_seq".to_owned()),
            Some("public.p_id_seq".to_owned()),
            Some("public.c_k_seq".to_owned()),
            Some("public.pt_id_seq".to_owned()),
            Some("public.pt_g_seq".to_owned()),
        ]]
    );
    // Dropping the renamed column still takes its owned sequence with it.
    c.batch_execute("ALTER TABLE users DROP COLUMN user_id").expect("drop renamed column");
    assert_eq!(regclass(&mut c, "users_id_seq"), None);
}

// ALTER TABLE ... RENAME TO keeps sequences owned by the table's columns (#306).
#[test]
fn alter_table_rename_table_updates_owned_sequences() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE oldt (id serial, k int);
         CREATE SEQUENCE oldk_seq OWNED BY oldt.k;
         ALTER TABLE oldt RENAME TO newt;",
    )
    .expect("setup and rename");
    let got: Vec<Vec<String>> = texts(
        &mut c,
        "SELECT c.relname, t.relname, a.attname, d.deptype
         FROM pg_depend d
         JOIN pg_class c ON c.oid = d.objid
         JOIN pg_class t ON t.oid = d.refobjid
         JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid
         WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
           AND c.relkind = 'S' AND t.relname = 'newt'
         ORDER BY c.relname",
    )
    .into_iter()
    .map(|r| r.into_iter().map(Option::unwrap_or_default).collect())
    .collect();
    assert_eq!(got, [["oldk_seq", "newt", "k", "a"], ["oldt_id_seq", "newt", "id", "a"]]);
    assert_eq!(
        texts(&mut c, "SELECT pg_get_serial_sequence('newt', 'id'), pg_get_serial_sequence('newt', 'k')"),
        [[Some("public.oldt_id_seq".to_owned()), Some("public.oldk_seq".to_owned())]]
    );
}

#[test]
fn alter_table_missing_table() {
    let (_db, mut c) = alter_setup();
    expect_code(c.batch_execute("ALTER TABLE nope ADD COLUMN x int"), "42P01");
}

/// The live columns of `t` as `name|attcollation`.
fn collations(c: &mut Client, t: &str) -> Vec<String> {
    texts(
        c,
        &format!(
            "SELECT attname, attcollation::int FROM pg_attribute \
             WHERE attrelid = '{t}'::regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
        ),
    )
    .into_iter()
    .map(|r| format!("{}|{}", r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default()))
    .collect()
}

// ALTER COLUMN TYPE accepts COLLATE and resets the collation to the new type's default when
// omitted, even for a change to the same type (#360).
#[test]
fn alter_column_type_collate_and_reset() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a text COLLATE \"C\", b text)").expect("create");
    assert_eq!(collations(&mut c, "t"), ["a|950", "b|100"]);
    c.batch_execute("ALTER TABLE t ALTER COLUMN a TYPE text").expect("reset collation");
    assert_eq!(collations(&mut c, "t"), ["a|100", "b|100"]);
    c.batch_execute("ALTER TABLE t ALTER COLUMN b TYPE text COLLATE \"C\"").expect("set collation");
    assert_eq!(collations(&mut c, "t"), ["a|100", "b|950"]);
    assert_eq!(
        texts(
            &mut c,
            "SELECT column_name, coalesce(collation_name::text, '-') FROM information_schema.columns \
             WHERE table_name = 't' ORDER BY ordinal_position"
        ),
        [[Some("a".into()), Some("-".into())], [Some("b".into()), Some("C".into())]]
    );
    // SET DATA TYPE and an explicit `USING` expression work with COLLATE.
    c.batch_execute("ALTER TABLE t ALTER COLUMN b SET DATA TYPE text COLLATE \"POSIX\" USING b::text COLLATE \"POSIX\"")
        .expect("set data type with using");
    assert_eq!(collations(&mut c, "t")[1], "b|951");
    c.batch_execute("ALTER TABLE t ALTER COLUMN b TYPE text COLLATE \"default\"").expect("explicit default");
    assert_eq!(collations(&mut c, "t")[1], "b|100");
    c.batch_execute("ALTER TABLE t ALTER COLUMN b TYPE text COLLATE \"C\"; ALTER TABLE t ALTER COLUMN b TYPE text").expect("reset again");
    assert_eq!(collations(&mut c, "t")[1], "b|100");
}

// COLLATE on a type that has no collations, an unknown collation, and their order against
// type resolution, missing columns, automatic casts and view dependencies.
#[test]
fn alter_column_type_collate_errors_and_ordering() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a text COLLATE \"C\");
         CREATE VIEW tv AS SELECT a FROM t;
         CREATE DOMAIN di AS int;
         CREATE TABLE d (x text);",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("ALTER TABLE t ALTER COLUMN a TYPE int COLLATE \"C\""), "42804");
    assert_eq!(message(&e), "collations are not supported by type integer");
    let e = expect_code(c.batch_execute("ALTER TABLE d ALTER COLUMN x TYPE di COLLATE \"C\""), "42804");
    assert_eq!(message(&e), "collations are not supported by type di");
    let e = expect_code(c.batch_execute("ALTER TABLE t ALTER COLUMN a TYPE text COLLATE nosuch"), "42704");
    assert_eq!(message(&e), "collation \"nosuch\" for encoding \"UTF8\" does not exist");
    // Unknown collations and unsupported types are checked before the automatic-cast error.
    let e = expect_code(c.batch_execute("ALTER TABLE d ALTER COLUMN x TYPE int COLLATE nosuch"), "42704");
    assert_eq!(message(&e), "collation \"nosuch\" for encoding \"UTF8\" does not exist");
    let e = expect_code(c.batch_execute("ALTER TABLE d ALTER COLUMN x TYPE int COLLATE \"C\""), "42804");
    assert_eq!(message(&e), "collations are not supported by type integer");
    // Type resolution and column existence come first.
    let e = expect_code(c.batch_execute("ALTER TABLE t ALTER COLUMN a TYPE nosuchtype COLLATE nosuch"), "42704");
    assert_eq!(message(&e), "type \"nosuchtype\" does not exist");
    let e = expect_code(c.batch_execute("ALTER TABLE t ALTER COLUMN missing TYPE nosuchtype COLLATE nosuch"), "42703");
    assert_eq!(message(&e), "column \"missing\" of relation \"t\" does not exist");
    // A view on the column still blocks the change.
    let e = expect_code(c.batch_execute("ALTER TABLE t ALTER COLUMN a TYPE text COLLATE \"POSIX\""), "0A000");
    assert_eq!(message(&e), "cannot alter type of a column used by a view or rule");
    // A second COLLATE is a syntax error at the second COLLATE.
    let e = expect_code(c.simple_query("ALTER TABLE d ALTER COLUMN x TYPE text COLLATE \"C\" COLLATE \"POSIX\""), "42601");
    assert_eq!(message(&e), "syntax error at or near \"COLLATE\"");
    // A failed statement leaves the collation untouched.
    assert_eq!(collations(&mut c, "t"), ["a|950"]);
}

// Domains restore their own collation as the default; arrays carry their element's; USING
// changes the type and collation together.
#[test]
fn alter_column_type_collate_domains_arrays_and_using() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN dc AS text COLLATE \"C\";
         CREATE TABLE d (x text, y text);
         CREATE TABLE arr (a text[] COLLATE \"C\");
         CREATE TABLE u (a text COLLATE \"C\");",
    )
    .expect("setup");
    c.batch_execute("ALTER TABLE d ALTER COLUMN x TYPE dc").expect("to domain");
    assert_eq!(collations(&mut c, "d"), ["x|950", "y|100"]);
    c.batch_execute("ALTER TABLE d ALTER COLUMN x TYPE text").expect("from domain");
    assert_eq!(collations(&mut c, "d"), ["x|100", "y|100"]);
    c.batch_execute("ALTER TABLE d ALTER COLUMN y TYPE dc COLLATE \"POSIX\"").expect("domain with collate");
    assert_eq!(collations(&mut c, "d")[1], "y|951");
    c.batch_execute("ALTER TABLE d ALTER COLUMN y TYPE dc").expect("domain reset");
    assert_eq!(collations(&mut c, "d")[1], "y|950");
    c.batch_execute("ALTER TABLE arr ALTER COLUMN a TYPE text[]").expect("array reset");
    assert_eq!(collations(&mut c, "arr"), ["a|100"]);
    c.batch_execute("ALTER TABLE arr ALTER COLUMN a TYPE text[] COLLATE \"POSIX\"").expect("array collate");
    assert_eq!(collations(&mut c, "arr"), ["a|951"]);
    c.batch_execute("ALTER TABLE u ALTER COLUMN a TYPE varchar(5) COLLATE \"POSIX\" USING a::varchar(5)").expect("using with collate");
    assert_eq!(collations(&mut c, "u"), ["a|951"]);
    assert_eq!(
        texts(&mut c, "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'u'::regclass AND attname = 'a'"),
        [[Some("character varying(5)".into())]]
    );
}

// TYPE changes recurse to inheritance children and partitions, carrying the COLLATE (or the
// reset) to them too.
#[test]
fn alter_column_type_collate_recurses_inheritance_and_partitions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a text COLLATE \"C\", b text);
         CREATE TABLE ch () INHERITS (p);
         CREATE TABLE pt (a text COLLATE \"C\", b text, k int) PARTITION BY RANGE (k);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
         ALTER TABLE p ALTER COLUMN a TYPE text, ALTER COLUMN b TYPE text COLLATE \"C\";
         ALTER TABLE pt ALTER COLUMN a TYPE text, ALTER COLUMN b TYPE text COLLATE \"POSIX\";",
    )
    .expect("setup and alter");
    let got: Vec<String> = texts(
        &mut c,
        "SELECT c.relname, a.attname, a.attcollation::int FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
         WHERE c.relname IN ('p', 'ch', 'pt', 'pt1') AND a.attnum > 0 ORDER BY c.relname, a.attname",
    )
    .into_iter()
    .map(|r| format!("{}|{}|{}", r[0].clone().expect("relname"), r[1].clone().expect("attname"), r[2].clone().expect("collation")))
    .collect();
    assert_eq!(got, ["ch|a|100", "ch|b|950", "p|a|100", "p|b|950", "pt|a|100", "pt|b|951", "pt|k|0", "pt1|a|100", "pt1|b|951", "pt1|k|0",]);
}

// Defaults and CHECK constraints keep their deparse; indexes rebuild with the column's new
// collation, preserving an explicit COLLATE only while it differs.
#[test]
fn alter_column_type_collate_deparse_and_indexes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE dep (x text COLLATE \"C\" DEFAULT 'a' CHECK (x <> 'z'));
         CREATE INDEX dep_x ON dep (x);
         ALTER TABLE dep ALTER COLUMN x TYPE text COLLATE \"POSIX\";",
    )
    .expect("setup and alter");
    assert_eq!(
        texts(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'dep'::regclass"),
        [[Some("'a'::text".into())]]
    );
    assert_eq!(
        texts(&mut c, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'dep'::regclass"),
        [[Some("CHECK ((x <> 'z'::text))".into())]]
    );
    assert_eq!(
        texts(&mut c, "SELECT pg_get_indexdef(indexrelid), indcollation::text FROM pg_index WHERE indrelid = 'dep'::regclass"),
        [[Some("CREATE INDEX dep_x ON public.dep USING btree (x)".into()), Some("951".into())]]
    );
    c.batch_execute("ALTER TABLE dep ALTER COLUMN x TYPE text").expect("reset");
    assert_eq!(collations(&mut c, "dep"), ["x|100"]);
    assert_eq!(
        texts(&mut c, "SELECT pg_get_indexdef(indexrelid), indcollation::text FROM pg_index WHERE indrelid = 'dep'::regclass"),
        [[Some("CREATE INDEX dep_x ON public.dep USING btree (x)".into()), Some("100".into())]]
    );
    // An explicit index collation that differs stays; one that becomes the column's is folded.
    c.batch_execute(
        "CREATE TABLE ix (a text COLLATE \"C\");
         CREATE INDEX ix_posix ON ix (a COLLATE \"POSIX\");
         CREATE INDEX ix_c ON ix (a COLLATE \"C\");
         ALTER TABLE ix ALTER COLUMN a TYPE text;",
    )
    .expect("explicit collations");
    let got = |c: &mut Client| -> Vec<String> {
        texts(
            c,
            "SELECT indexrelid::regclass::text, pg_get_indexdef(indexrelid), indcollation::text \
             FROM pg_index WHERE indrelid = 'ix'::regclass ORDER BY 1",
        )
        .into_iter()
        .map(|r| format!("{}|{}|{}", r[0].clone().expect("index"), r[1].clone().expect("def"), r[2].clone().expect("collation")))
        .collect()
    };
    assert_eq!(
        got(&mut c),
        [
            "ix_c|CREATE INDEX ix_c ON public.ix USING btree (a)|100",
            "ix_posix|CREATE INDEX ix_posix ON public.ix USING btree (a COLLATE \"POSIX\")|951",
        ]
    );
    c.batch_execute("ALTER TABLE ix ALTER COLUMN a TYPE text COLLATE \"POSIX\"").expect("match explicit");
    assert_eq!(
        got(&mut c),
        ["ix_c|CREATE INDEX ix_c ON public.ix USING btree (a)|951", "ix_posix|CREATE INDEX ix_posix ON public.ix USING btree (a)|951",]
    );
    c.batch_execute("ALTER TABLE ix ALTER COLUMN a TYPE text").expect("follow column");
    assert_eq!(
        got(&mut c),
        ["ix_c|CREATE INDEX ix_c ON public.ix USING btree (a)|100", "ix_posix|CREATE INDEX ix_posix ON public.ix USING btree (a)|100",]
    );
}

fn err_position(e: &postgres::Error) -> Option<u32> {
    match e.as_db_error()?.position()? {
        postgres::error::ErrorPosition::Original(p) => Some(*p),
        postgres::error::ErrorPosition::Internal { .. } => None,
    }
}

// The rewrite tracks action parentheses (including empty parens and nested calls) so a
// later COLLATE is still stripped and attached to its own action.
#[test]
fn alter_column_type_collate_after_nested_parens_and_multiple_actions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a text COLLATE \"C\", b text, c text, ts timestamp);
         ALTER TABLE t
           ALTER COLUMN ts SET DEFAULT now(),
           ADD CHECK (length(coalesce(a, 'x')) > 0),
           ALTER COLUMN a TYPE text COLLATE \"POSIX\";
         ALTER TABLE t
           ALTER COLUMN b SET DEFAULT upper(lower(concat('a', 'b'))),
           ALTER COLUMN c TYPE text COLLATE \"C\";",
    )
    .expect("multi-action alter");
    assert_eq!(collations(&mut c, "t"), ["a|951", "b|100", "c|950", "ts|0"]);
    assert_eq!(
        texts(&mut c, "SELECT count(*)::text FROM pg_constraint WHERE conrelid = 't'::regclass AND contype = 'c'"),
        [[Some("1".into())]]
    );
    c.batch_execute("INSERT INTO t (a, c) VALUES ('x', 'z')").expect("insert");
    assert_eq!(texts(&mut c, "SELECT b FROM t"), [[Some("AB".into())]]);
}

// Schema-qualified collations resolve like Postgres: builtins live in pg_catalog, missing
// schemas fail with 3F000, and existing schemas without that collation with 42704.
#[test]
fn alter_column_type_collate_schema_qualified() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE sch (a text COLLATE \"C\")").expect("setup");
    c.batch_execute("ALTER TABLE sch ALTER COLUMN a TYPE text COLLATE pg_catalog.\"C\"").expect("qualified C");
    assert_eq!(collations(&mut c, "sch"), ["a|950"]);
    c.batch_execute("ALTER TABLE sch ALTER COLUMN a TYPE text COLLATE pg_catalog.\"POSIX\"").expect("qualified POSIX");
    assert_eq!(collations(&mut c, "sch"), ["a|951"]);
    let e = expect_code(c.batch_execute("ALTER TABLE sch ALTER COLUMN a TYPE text COLLATE noschema.\"C\""), "3F000");
    assert_eq!(message(&e), "schema \"noschema\" does not exist");
    let e = expect_code(c.batch_execute("ALTER TABLE sch ALTER COLUMN a TYPE text COLLATE pg_catalog.nosuch"), "42704");
    assert_eq!(message(&e), "collation \"pg_catalog.nosuch\" for encoding \"UTF8\" does not exist");
    let e = expect_code(c.batch_execute("ALTER TABLE sch ALTER COLUMN a TYPE text COLLATE public.\"C\""), "42704");
    assert_eq!(message(&e), "collation \"public.C\" for encoding \"UTF8\" does not exist");
    c.batch_execute("CREATE TABLE sch_ok (a text COLLATE pg_catalog.\"C\")").expect("create qualified");
    assert_eq!(collations(&mut c, "sch_ok"), ["a|950"]);
    let e = expect_code(c.batch_execute("CREATE TABLE sch_bad (a text COLLATE noschema.\"C\")"), "3F000");
    assert_eq!(message(&e), "schema \"noschema\" does not exist");
    let e = expect_code(c.batch_execute("CREATE TABLE sch_bad2 (a text COLLATE public.\"C\")"), "42704");
    assert_eq!(message(&e), "collation \"public.C\" for encoding \"UTF8\" does not exist");
    assert_eq!(collations(&mut c, "sch"), ["a|951"]);
}

// A duplicate COLLATE is a syntax error at the second clause, not the first.
#[test]
fn alter_column_type_collate_duplicate_position() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE dup (a text COLLATE \"C\")").expect("setup");
    let sql = "ALTER TABLE dup ALTER COLUMN a TYPE text COLLATE \"C\" COLLATE \"POSIX\"";
    let e = expect_code(c.simple_query(sql), "42601");
    assert_eq!(message(&e), "syntax error at or near \"COLLATE\"");
    let second = u32::try_from(sql.rfind("COLLATE").expect("second COLLATE") + 1).expect("position");
    assert_eq!(err_position(&e), Some(second));
    assert_eq!(collations(&mut c, "dup"), ["a|950"]);
}

// An explicit COLLATE "default" overrides a domain's typcollation (100, not 950), and indexes
// on domain columns take the domain's collation when the column has none.
#[test]
fn alter_column_type_collate_domain_explicit_default_and_indexes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN dc AS text COLLATE \"C\";
         CREATE TABLE dt (a dc, b dc COLLATE \"default\", c dc COLLATE \"C\", d dc COLLATE \"POSIX\");
         CREATE TABLE dtp (a dc PRIMARY KEY);
         CREATE INDEX dt_a ON dt (a);
         CREATE INDEX dt_b ON dt (b);
         CREATE INDEX dt_d ON dt (d);",
    )
    .expect("setup");
    assert_eq!(collations(&mut c, "dt"), ["a|950", "b|100", "c|950", "d|951"]);
    assert_eq!(
        texts(
            &mut c,
            "SELECT column_name, coalesce(collation_name::text, '-') FROM information_schema.columns \
             WHERE table_name = 'dt' ORDER BY ordinal_position"
        ),
        [
            [Some("a".into()), Some("C".into())],
            [Some("b".into()), Some("-".into())],
            [Some("c".into()), Some("C".into())],
            [Some("d".into()), Some("POSIX".into())],
        ]
    );
    let index_collations = |c: &mut Client| -> Vec<String> {
        texts(
            c,
            "SELECT indexrelid::regclass::text, indcollation::text FROM pg_index \
             WHERE indrelid = 'dt'::regclass ORDER BY 1",
        )
        .into_iter()
        .map(|r| format!("{}|{}", r[0].clone().expect("index"), r[1].clone().expect("collation")))
        .collect()
    };
    assert_eq!(index_collations(&mut c), ["dt_a|950", "dt_b|100", "dt_d|951"]);
    assert_eq!(texts(&mut c, "SELECT indcollation::text FROM pg_index WHERE indrelid = 'dtp'::regclass"), [[Some("950".into())]]);
    c.batch_execute(
        "ALTER TABLE dt ALTER COLUMN a TYPE dc COLLATE \"default\";
         ALTER TABLE dt ALTER COLUMN b TYPE dc;
         ALTER TABLE dt ALTER COLUMN d TYPE dc;",
    )
    .expect("alter domain collations");
    assert_eq!(collations(&mut c, "dt"), ["a|100", "b|950", "c|950", "d|950"]);
    assert_eq!(index_collations(&mut c), ["dt_a|100", "dt_b|950", "dt_d|950"]);
    assert_eq!(
        texts(
            &mut c,
            "SELECT column_name, coalesce(collation_name::text, '-') FROM information_schema.columns \
             WHERE table_name = 'dt' ORDER BY ordinal_position"
        ),
        [
            [Some("a".into()), Some("-".into())],
            [Some("b".into()), Some("C".into())],
            [Some("c".into()), Some("C".into())],
            [Some("d".into()), Some("C".into())],
        ]
    );
}

// Expression index keys take the changed column's collation only when the expression's own
// type is collatable, and a column retyped to a non-collatable type loses stale explicit
// index collations.
#[test]
fn alter_column_type_collate_expression_indexes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE ex (a text COLLATE \"C\");
         CREATE INDEX ex_lower ON ex ((lower(a)));
         CREATE INDEX ex_cast ON ex ((a::int));
         CREATE INDEX ex_mixed ON ex ((lower(a)), (a::int));
         ALTER TABLE ex ALTER COLUMN a TYPE text COLLATE \"POSIX\";",
    )
    .expect("expression indexes");
    let got: Vec<String> =
        texts(&mut c, "SELECT indexrelid::regclass::text, indcollation::text FROM pg_index WHERE indrelid = 'ex'::regclass ORDER BY 1")
            .into_iter()
            .map(|r| format!("{}|{}", r[0].clone().expect("index"), r[1].clone().expect("collation")))
            .collect();
    assert_eq!(got, ["ex_cast|0", "ex_lower|951", "ex_mixed|951 0"]);
    // An explicit index collation on a column retyped to a non-collatable type is an error,
    // as in Postgres' index rebuild.
    c.batch_execute(
        "CREATE TABLE nx (a text COLLATE \"C\");
         CREATE INDEX nx_explicit ON nx (a COLLATE \"POSIX\");
         CREATE INDEX nx_plain ON nx (a);",
    )
    .expect("non-collatable column setup");
    let e = expect_code(c.batch_execute("ALTER TABLE nx ALTER COLUMN a TYPE int USING a::int"), "42804");
    assert_eq!(message(&e), "collations are not supported by type integer");
    assert_eq!(collations(&mut c, "nx"), ["a|950"]);
    assert_eq!(
        texts(
            &mut c,
            "SELECT indexrelid::regclass::text, pg_get_indexdef(indexrelid), indcollation::text \
             FROM pg_index WHERE indrelid = 'nx'::regclass ORDER BY 1"
        ),
        [
            [
                Some("nx_explicit".into()),
                Some("CREATE INDEX nx_explicit ON public.nx USING btree (a COLLATE \"POSIX\")".into()),
                Some("951".into())
            ],
            [Some("nx_plain".into()), Some("CREATE INDEX nx_plain ON public.nx USING btree (a)".into()), Some("950".into())],
        ]
    );
    // Once the explicit collation has been folded away by a matching column change, retyping
    // to a non-collatable type clears the index key's collation.
    c.batch_execute(
        "CREATE TABLE fe (a text COLLATE \"C\");
         CREATE INDEX fe_exp ON fe (a COLLATE \"POSIX\");
         ALTER TABLE fe ALTER COLUMN a TYPE text COLLATE \"POSIX\";
         ALTER TABLE fe ALTER COLUMN a TYPE int USING a::int;",
    )
    .expect("folded explicit collation");
    assert_eq!(
        texts(&mut c, "SELECT pg_get_indexdef(indexrelid), indcollation::text FROM pg_index WHERE indrelid = 'fe'::regclass"),
        [[Some("CREATE INDEX fe_exp ON public.fe USING btree (a)".into()), Some("0".into())]]
    );
}
