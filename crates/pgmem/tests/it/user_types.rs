//! User-defined types: enums (`CREATE TYPE ... AS ENUM`, `ALTER TYPE ... ADD / RENAME VALUE`),
//! domains (constraints, defaults, `ALTER DOMAIN`), composite types (row values, field access,
//! field assignment) and the catalog rows clients read to decode them.

use crate::support::{expect_code, message, setup, text_value, texts};
use postgres::types::Kind;

fn one(c: &mut postgres::Client, sql: &str) -> String {
    text_value(c, sql).unwrap_or_else(|| "NULL".into())
}

fn detail(e: &postgres::Error) -> Option<String> {
    e.as_db_error().and_then(|d| d.detail().map(str::to_owned))
}

#[test]
fn enums_order_by_declaration_and_reject_unknown_labels() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy'); \
         CREATE TABLE person (name text, m mood); \
         INSERT INTO person VALUES ('a', 'happy'), ('b', 'sad'), ('c', 'ok')",
    )
    .expect("setup");
    let rows = texts(&mut c, "SELECT name FROM person WHERE m > 'sad' ORDER BY m DESC");
    assert_eq!(rows, vec![vec![Some("a".to_owned())], vec![Some("c".to_owned())]]);
    assert_eq!(one(&mut c, "SELECT enum_range(NULL::mood)"), "{sad,ok,happy}");
    assert_eq!(one(&mut c, "SELECT enum_range('ok'::mood, NULL)"), "{ok,happy}");
    assert_eq!(one(&mut c, "SELECT max(m)::text || '/' || min(m)::text FROM person"), "happy/sad");
    let e = expect_code(c.simple_query("INSERT INTO person VALUES ('d', 'angry')"), "22P02");
    assert_eq!(message(&e), "invalid input value for enum mood: \"angry\"");
    let e = expect_code(c.simple_query("SELECT m = 'happy'::text FROM person"), "42883");
    assert_eq!(message(&e), "operator does not exist: mood = text");
}

#[test]
fn alter_enum_add_and_rename_values() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy'); \
         CREATE TABLE person (m mood); INSERT INTO person VALUES ('ok')",
    )
    .expect("setup");
    c.batch_execute("ALTER TYPE mood ADD VALUE 'meh' BEFORE 'ok'").expect("before");
    c.batch_execute("ALTER TYPE mood ADD VALUE 'ecstatic' AFTER 'happy'").expect("after");
    c.batch_execute("ALTER TYPE mood ADD VALUE 'blue' BEFORE 'sad'").expect("first");
    c.batch_execute("ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'").expect("rename");
    assert_eq!(one(&mut c, "SELECT enum_range(NULL::mood)"), "{blue,sad,meh,fine,happy,ecstatic}");
    // Stored values follow the rename.
    assert_eq!(one(&mut c, "SELECT m FROM person"), "fine");
    let labels = texts(&mut c, "SELECT enumlabel FROM pg_enum WHERE enumtypid = 'mood'::regtype ORDER BY enumsortorder");
    let labels: Vec<String> = labels.into_iter().filter_map(|r| r[0].clone()).collect();
    assert_eq!(labels, ["blue", "sad", "meh", "fine", "happy", "ecstatic"]);

    let e = expect_code(c.simple_query("ALTER TYPE mood ADD VALUE 'sad'"), "42710");
    assert_eq!(message(&e), "enum label \"sad\" already exists");
    c.batch_execute("ALTER TYPE mood ADD VALUE IF NOT EXISTS 'sad'").expect("if not exists");
    let e = expect_code(c.simple_query("ALTER TYPE mood ADD VALUE 'x' BEFORE 'nope'"), "22023");
    assert_eq!(message(&e), "\"nope\" is not an existing enum label");
    let e = expect_code(c.simple_query("CREATE TYPE mood AS ENUM ('x')"), "42710");
    assert_eq!(message(&e), "type \"mood\" already exists");
    expect_code(c.simple_query("CREATE TYPE dup AS ENUM ('a', 'a')"), "23505");
}

/// `check_safe_enum_use`: a label `ALTER TYPE ... ADD VALUE` added cannot be used until the
/// transaction that added it commits (55P04), wherever text becomes the enum (`enum_in`) and
/// in the enum functions that return it.
#[test]
fn new_enum_values_are_unusable_until_commit() {
    const HINT: &str = "New enum values must be committed before they can be used.";
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE mood AS ENUM ('a', 'b'); CREATE TABLE t (m mood)").expect("setup");
    let unsafe_use = |c: &mut postgres::Client, setup: &str, sql: &str| {
        c.batch_execute(&format!("BEGIN; {setup}")).expect(setup);
        let e = expect_code(c.simple_query(sql), "55P04");
        assert_eq!(message(&e), "unsafe use of new value \"zz\" of enum type mood", "{sql}");
        assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some(HINT), "{sql}");
        c.batch_execute("ROLLBACK").expect("rollback");
    };
    let add = "ALTER TYPE mood ADD VALUE 'zz'";
    for sql in [
        "INSERT INTO t VALUES ('zz')",
        "ALTER TABLE t ALTER COLUMN m SET DEFAULT 'zz'",
        "CREATE TABLE t2 (v mood DEFAULT 'zz')",
        "ALTER TABLE t ADD CONSTRAINT c CHECK (m <> 'zz')",
        "SELECT 'zz'::mood",
        "SELECT 'zz'::text::mood",
        "SELECT '{a,zz}'::mood[]",
        "SELECT m FROM t WHERE m = 'zz'",
        "SELECT enum_range(NULL::mood)",
        "SELECT enum_last(NULL::mood)",
    ] {
        unsafe_use(&mut c, add, sql);
    }
    // The enum functions check only the labels they return.
    unsafe_use(&mut c, "ALTER TYPE mood ADD VALUE 'zz' BEFORE 'a'", "SELECT enum_first(NULL::mood)");
    unsafe_use(&mut c, "ALTER TYPE mood ADD VALUE 'zz' BEFORE 'a'", "SELECT enum_range(NULL, 'a'::mood)");
    unsafe_use(&mut c, "ALTER TYPE mood ADD VALUE 'zz' AFTER 'a'", "SELECT enum_range('a'::mood, 'b'::mood)");
    c.batch_execute("BEGIN; ALTER TYPE mood ADD VALUE 'zz' BEFORE 'a'").expect("before");
    assert_eq!(one(&mut c, "SELECT enum_last(NULL::mood)"), "b");
    assert_eq!(one(&mut c, "SELECT enum_range('a'::mood, NULL)"), "{a,b}");
    assert_eq!(one(&mut c, "SELECT 'a'::mood < 'b'::mood"), "t");
    // The catalog row is there; only its use as a value is refused.
    let labels = texts(&mut c, "SELECT enumlabel FROM pg_enum WHERE enumtypid = 'mood'::regtype ORDER BY enumsortorder");
    let labels: Vec<String> = labels.into_iter().filter_map(|r| r[0].clone()).collect();
    assert_eq!(labels, ["zz", "a", "b"]);
    c.batch_execute("ROLLBACK").expect("rollback");
    // Renaming keeps the label's identity, so it stays unsafe.
    c.batch_execute("BEGIN; ALTER TYPE mood ADD VALUE 'zz'; ALTER TYPE mood RENAME VALUE 'zz' TO 'yy'").expect("rename");
    let e = expect_code(c.simple_query("SELECT 'yy'::mood"), "55P04");
    assert_eq!(message(&e), "unsafe use of new value \"yy\" of enum type mood");
    c.batch_execute("ROLLBACK").expect("rollback");
    // IF NOT EXISTS of an existing label adds nothing.
    c.batch_execute("BEGIN; ALTER TYPE mood ADD VALUE IF NOT EXISTS 'a'").expect("if not exists");
    assert_eq!(one(&mut c, "SELECT 'a'::mood"), "a");
    c.batch_execute("ROLLBACK").expect("rollback");
    // A label added in a savepoint that rolled back no longer exists.
    c.batch_execute("BEGIN; SAVEPOINT s; ALTER TYPE mood ADD VALUE 'zz'; ROLLBACK TO s").expect("rollback to");
    expect_code(c.simple_query("SELECT 'zz'::mood"), "22P02");
    c.batch_execute("ROLLBACK").expect("rollback");
    // Releasing the savepoint does not commit it.
    unsafe_use(&mut c, "SAVEPOINT s; ALTER TYPE mood ADD VALUE 'zz'; RELEASE s", "SELECT 'zz'::mood");
    // In one simple-query string the statements share an implicit transaction.
    let e = expect_code(c.batch_execute("ALTER TYPE mood ADD VALUE 'qq'; SELECT 'qq'::mood"), "55P04");
    assert_eq!(message(&e), "unsafe use of new value \"qq\" of enum type mood");
    expect_code(c.simple_query("SELECT 'qq'::mood"), "22P02");
    // After the error is rolled back to a savepoint, the label commits with the transaction.
    c.batch_execute("BEGIN; ALTER TYPE mood ADD VALUE 'zz'; SAVEPOINT s").expect("add");
    expect_code(c.simple_query("SELECT 'zz'::mood"), "55P04");
    c.batch_execute("ROLLBACK TO s; COMMIT").expect("commit");
    c.batch_execute("INSERT INTO t VALUES ('zz'); ALTER TABLE t ALTER COLUMN m SET DEFAULT 'zz'").expect("committed");
    assert_eq!(one(&mut c, "SELECT enum_range(NULL::mood)"), "{a,b,zz}");
    assert_eq!(one(&mut c, "SELECT m FROM t"), "zz");
}

/// A label added to a type the same transaction created is safe, but only when both the
/// type and the label were made outside any savepoint (`EnumValuesCreate` registers the type
/// only at top level, and `AddEnumLabel` trusts the registration only at top level).
#[test]
fn new_values_of_a_type_created_in_the_transaction() {
    let (_db, mut c) = setup();
    c.batch_execute("BEGIN; CREATE TYPE m2 AS ENUM ('x'); ALTER TYPE m2 ADD VALUE 'y'; SAVEPOINT s").expect("create");
    assert_eq!(one(&mut c, "SELECT 'y'::m2"), "y");
    assert_eq!(one(&mut c, "SELECT enum_range(NULL::m2)"), "{x,y}");
    c.batch_execute("CREATE TABLE t (v m2 DEFAULT 'y'); INSERT INTO t DEFAULT VALUES").expect("default");
    assert_eq!(one(&mut c, "SELECT v FROM t"), "y");
    c.batch_execute("ROLLBACK").expect("rollback");
    // Renaming the type keeps its identity.
    c.batch_execute("BEGIN; CREATE TYPE m2 AS ENUM ('x'); ALTER TYPE m2 RENAME TO m3; ALTER TYPE m3 ADD VALUE 'y'").expect("rename");
    assert_eq!(one(&mut c, "SELECT 'y'::m3"), "y");
    c.batch_execute("ROLLBACK").expect("rollback");
    // The exemption is per type.
    c.batch_execute("CREATE TYPE mood AS ENUM ('a')").expect("mood");
    c.batch_execute("BEGIN; ALTER TYPE mood ADD VALUE 'zz'; CREATE TYPE m2 AS ENUM ('x'); ALTER TYPE m2 ADD VALUE 'y'").expect("two types");
    assert_eq!(one(&mut c, "SELECT 'y'::m2"), "y");
    expect_code(c.simple_query("SELECT 'zz'::mood"), "55P04");
    c.batch_execute("ROLLBACK").expect("rollback");
    // An implicit transaction counts too.
    c.batch_execute("CREATE TYPE m4 AS ENUM ('x'); ALTER TYPE m4 ADD VALUE 'y'; SELECT 'y'::m4").expect("implicit");
    c.batch_execute("DROP TYPE m4").expect("drop");
    for (setup, why) in [
        ("CREATE TYPE m2 AS ENUM ('x'); SAVEPOINT s; ALTER TYPE m2 ADD VALUE 'y'", "label added in a savepoint"),
        ("CREATE TYPE m2 AS ENUM ('x'); SAVEPOINT s; ALTER TYPE m2 ADD VALUE 'y'; RELEASE s", "label added in a released savepoint"),
        ("SAVEPOINT s; CREATE TYPE m2 AS ENUM ('x'); ALTER TYPE m2 ADD VALUE 'y'", "type and label in a savepoint"),
        ("SAVEPOINT s; CREATE TYPE m2 AS ENUM ('x'); RELEASE s; ALTER TYPE m2 ADD VALUE 'y'", "type created in a savepoint"),
        // ROLLBACK TO keeps the savepoint open, so the next label is added inside it.
        (
            "CREATE TYPE m2 AS ENUM ('x'); SAVEPOINT s; ALTER TYPE m2 ADD VALUE 'z'; ROLLBACK TO s; ALTER TYPE m2 ADD VALUE 'y'",
            "label added after ROLLBACK TO",
        ),
    ] {
        c.batch_execute(&format!("BEGIN; {setup}")).expect(why);
        let e = expect_code(c.simple_query("SELECT 'y'::m2"), "55P04");
        assert_eq!(message(&e), "unsafe use of new value \"y\" of enum type m2", "{why}");
        c.batch_execute("ROLLBACK").expect("rollback");
    }
    // Labels the type was created with are always safe.
    c.batch_execute("BEGIN; SAVEPOINT s; CREATE TYPE m2 AS ENUM ('x'); RELEASE s").expect("create in savepoint");
    assert_eq!(one(&mut c, "SELECT 'x'::m2"), "x");
    c.batch_execute("ROLLBACK").expect("rollback");
}

/// PL/pgSQL exception blocks are subtransactions: a type or label made inside them is not
/// eligible for the CREATE TYPE + ADD VALUE exemption, while the handler runs back at the
/// caller's level (verified against PostgreSQL 18).
#[test]
fn enum_subtransaction_nesting_in_plpgsql() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE log (x text);
         CREATE FUNCTION add_inside_exception() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           BEGIN
             ALTER TYPE mood ADD VALUE 'b';
             RETURN 'b'::mood::text;
           EXCEPTION WHEN others THEN
             RETURN SQLSTATE;
           END;
         END $$;
         CREATE FUNCTION create_inside_exception() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           BEGIN
             CREATE TYPE mt AS ENUM ('x');
             ALTER TYPE mt ADD VALUE 'y';
             RETURN 'y'::mt::text;
           EXCEPTION WHEN others THEN
             RETURN SQLSTATE;
           END;
         END $$;
         CREATE FUNCTION handler_create() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           BEGIN
             RAISE EXCEPTION 'x';
           EXCEPTION WHEN others THEN
             CREATE TYPE ht AS ENUM ('x');
             ALTER TYPE ht ADD VALUE 'y';
             RETURN 'y'::ht::text;
           END;
         END $$;
         CREATE FUNCTION no_handler() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           CREATE TYPE nt AS ENUM ('x');
           ALTER TYPE nt ADD VALUE 'y';
           RETURN 'y'::nt::text;
         END $$;
         CREATE FUNCTION block_then_top_level() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           BEGIN
             INSERT INTO log VALUES ('x');
           EXCEPTION WHEN others THEN NULL;
           END;
           ALTER TYPE t10 ADD VALUE 'y';
           RETURN 'y'::t10::text;
         END $$;
         CREATE FUNCTION savepoint_create_add() RETURNS text LANGUAGE plpgsql AS $$
         BEGIN
           CREATE TYPE st AS ENUM ('x');
           ALTER TYPE st ADD VALUE 'y';
           RETURN 'y'::st::text;
         END $$",
    )
    .expect("functions");
    // A type made at top level in this transaction, with ADD VALUE inside an exception block.
    c.batch_execute("BEGIN; CREATE TYPE mood AS ENUM ('a')").expect("mood");
    assert_eq!(one(&mut c, "SELECT add_inside_exception()"), "55P04");
    c.batch_execute("ROLLBACK").expect("rollback");
    // Type created inside an exception block: neither the type nor its label is exempt.
    assert_eq!(one(&mut c, "SELECT create_inside_exception()"), "55P04");
    // The handler runs outside the rolled-back block: creating and adding there is safe.
    c.batch_execute("BEGIN").expect("begin");
    assert_eq!(one(&mut c, "SELECT handler_create()"), "y");
    c.batch_execute("ROLLBACK").expect("rollback");
    // No exception block means top-level transaction level.
    c.batch_execute("BEGIN").expect("begin");
    assert_eq!(one(&mut c, "SELECT no_handler()"), "y");
    c.batch_execute("ROLLBACK").expect("rollback");
    // After a successful block that wrote, the function is back at top-level level.
    c.batch_execute("BEGIN; CREATE TYPE t10 AS ENUM ('x')").expect("t10");
    assert_eq!(one(&mut c, "SELECT block_then_top_level()"), "y");
    c.batch_execute("ROLLBACK").expect("rollback");
    // An explicit savepoint also raises the function body's subtransaction level.
    c.batch_execute("BEGIN; SAVEPOINT s").expect("savepoint");
    expect_code(c.simple_query("SELECT savepoint_create_add()"), "55P04");
    c.batch_execute("ROLLBACK").expect("rollback");
}

#[test]
fn drop_type_reports_dependents_and_cascades() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE mood AS ENUM ('sad', 'ok'); CREATE TABLE person (n text, m mood, ms mood[])").expect("setup");
    let e = expect_code(c.simple_query("DROP TYPE mood"), "2BP01");
    assert_eq!(message(&e), "cannot drop type mood because other objects depend on it");
    assert_eq!(
        detail(&e).as_deref(),
        Some("column ms of table person depends on type mood[]\ncolumn m of table person depends on type mood")
    );
    c.batch_execute("DROP TYPE mood CASCADE").expect("cascade");
    let cols = texts(&mut c, "SELECT column_name FROM information_schema.columns WHERE table_name = 'person'");
    assert_eq!(cols, vec![vec![Some("n".to_owned())]]);
    let e = expect_code(c.simple_query("DROP TYPE person"), "2BP01");
    assert_eq!(message(&e), "cannot drop type person because table person requires it");
    expect_code(c.simple_query("DROP TYPE nope"), "42704");
    c.batch_execute("DROP TYPE IF EXISTS nope").expect("if exists");
}

#[test]
fn domains_check_constraints_on_casts_and_writes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN posint AS integer CHECK (VALUE > 0); \
         CREATE DOMAIN email AS text NOT NULL CHECK (VALUE ~ '@'); \
         CREATE DOMAIN short_code AS varchar(3) DEFAULT 'abc'; \
         CREATE TABLE acct (id posint, mail email, code short_code)",
    )
    .expect("setup");
    c.batch_execute("INSERT INTO acct (id, mail) VALUES (1, 'a@b')").expect("insert");
    assert_eq!(texts(&mut c, "SELECT code, pg_typeof(id)::text FROM acct"), vec![vec![Some("abc".to_owned()), Some("posint".to_owned())]]);
    let e = expect_code(c.simple_query("INSERT INTO acct (id, mail) VALUES (0, 'a@b')"), "23514");
    assert_eq!(message(&e), "value for domain posint violates check constraint \"posint_check\"");
    let e = expect_code(c.simple_query("INSERT INTO acct (id, mail) VALUES (2, NULL)"), "23502");
    assert_eq!(message(&e), "domain email does not allow null values");
    let e = expect_code(c.simple_query("INSERT INTO acct (id) VALUES (3)"), "23502");
    assert_eq!(message(&e), "domain email does not allow null values");
    let e = expect_code(c.simple_query("INSERT INTO acct (id, mail, code) VALUES (4, 'x@y', 'toolong')"), "22001");
    assert_eq!(message(&e), "value too long for type character varying(3)");
    expect_code(c.simple_query("UPDATE acct SET id = -5"), "23514");
    expect_code(c.simple_query("SELECT (-1)::posint"), "23514");
    // Operators see the base type.
    assert_eq!(
        texts(&mut c, "SELECT 5::posint + 1, pg_typeof(5::posint + 1)::text"),
        vec![vec![Some("6".to_owned()), Some("integer".to_owned())]]
    );
}

#[test]
fn domain_columns_are_described_by_their_base_type() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE DOMAIN posint AS integer CHECK (VALUE > 0); CREATE TABLE t (id posint)").expect("setup");
    let stmt = c.prepare("SELECT id FROM t").expect("prepare");
    assert_eq!(stmt.columns()[0].type_(), &postgres::types::Type::INT4);
    c.batch_execute("INSERT INTO t VALUES (7)").expect("insert");
    let id: i32 = c.query_one("SELECT id FROM t", &[]).expect("query").get(0);
    assert_eq!(id, 7);
}

#[test]
fn alter_domain_validates_stored_values() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN posint AS integer CHECK (VALUE > 0); CREATE TABLE acct (id posint); INSERT INTO acct VALUES (5), (NULL)",
    )
    .expect("setup");
    let e = expect_code(c.simple_query("ALTER DOMAIN posint ADD CONSTRAINT big CHECK (VALUE > 10)"), "23514");
    assert_eq!(message(&e), "column \"id\" of table \"acct\" contains values that violate the new constraint");
    c.batch_execute("ALTER DOMAIN posint ADD CHECK (VALUE > 10) NOT VALID").expect("not valid");
    let cons = texts(&mut c, "SELECT conname, convalidated::text FROM pg_constraint WHERE contypid = 'posint'::regtype ORDER BY 1");
    assert_eq!(
        cons,
        vec![
            vec![Some("posint_check".to_owned()), Some("true".to_owned())],
            vec![Some("posint_check1".to_owned()), Some("false".to_owned())]
        ]
    );
    expect_code(c.simple_query("INSERT INTO acct VALUES (6)"), "23514");
    let e = expect_code(c.simple_query("ALTER DOMAIN posint SET NOT NULL"), "23502");
    assert_eq!(message(&e), "column \"id\" of table \"acct\" contains null values");
    let e = expect_code(c.simple_query("ALTER DOMAIN posint DROP CONSTRAINT nope"), "42704");
    assert_eq!(message(&e), "constraint \"nope\" of domain \"posint\" does not exist");
    c.batch_execute("ALTER DOMAIN posint DROP CONSTRAINT posint_check1").expect("drop");
    c.batch_execute("INSERT INTO acct VALUES (6)").expect("insert after drop");
}

#[test]
fn composite_values_fields_and_assignment() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE address AS (street text, zip int); \
         CREATE TABLE customer (id int, addr address); \
         INSERT INTO customer VALUES (1, ROW('Main St', 12345)), (2, '(\"Elm, Rd\",)'), (3, NULL)",
    )
    .expect("setup");
    assert_eq!(
        texts(&mut c, "SELECT addr, (addr).street, (addr).zip FROM customer ORDER BY id"),
        vec![
            vec![Some("(\"Main St\",12345)".to_owned()), Some("Main St".to_owned()), Some("12345".to_owned())],
            vec![Some("(\"Elm, Rd\",)".to_owned()), Some("Elm, Rd".to_owned()), None],
            vec![None, None, None],
        ]
    );
    c.batch_execute("UPDATE customer SET addr.zip = 99999 WHERE id IN (1, 3)").expect("field assignment");
    assert_eq!(
        texts(&mut c, "SELECT (addr).* FROM customer WHERE id = 1"),
        vec![vec![Some("Main St".to_owned()), Some("99999".to_owned())]]
    );
    assert_eq!(one(&mut c, "SELECT addr FROM customer WHERE id = 3"), "(,99999)");
    assert_eq!(one(&mut c, "SELECT c FROM customer c WHERE id = 1"), "(1,\"(\"\"Main St\"\",99999)\")");
    assert_eq!(one(&mut c, "SELECT ROW(1, 'a', NULL)"), "(1,a,)");
    let e = expect_code(c.simple_query("SELECT ROW('a', 2, 3)::address"), "42846");
    assert_eq!(detail(&e).as_deref(), Some("Input has too many columns."));
    let e = expect_code(c.simple_query("SELECT '(a,b)'::address"), "22P02");
    assert_eq!(message(&e), "invalid input syntax for type integer: \"b\"");
    let e = expect_code(c.simple_query("SELECT (ROW('a', 1)::address).nope"), "42703");
    assert_eq!(message(&e), "column \"nope\" not found in data type address");
}

#[test]
fn clients_can_load_user_types_from_the_catalog() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('sad', 'happy'); \
         CREATE TYPE address AS (street text, zip int); \
         CREATE DOMAIN posint AS integer CHECK (VALUE > 0)",
    )
    .expect("setup");
    // tokio-postgres resolves unknown OIDs through pg_type, pg_enum and pg_attribute.
    let stmt = c.prepare("SELECT 'sad'::mood, ARRAY['happy']::mood[], ROW('x', 1)::address").expect("prepare");
    let types: Vec<_> = stmt.columns().iter().map(|col| col.type_().clone()).collect();
    assert_eq!(types[0].name(), "mood");
    assert_eq!(types[0].kind(), &Kind::Enum(vec!["sad".to_owned(), "happy".to_owned()]));
    assert_eq!(types[1].name(), "_mood");
    assert!(matches!(types[1].kind(), Kind::Array(e) if e.name() == "mood"));
    assert_eq!(types[2].name(), "address");
    match types[2].kind() {
        Kind::Composite(fields) => {
            let names: Vec<&str> = fields.iter().map(postgres::types::Field::name).collect();
            assert_eq!(names, ["street", "zip"]);
        }
        other => panic!("expected a composite, got {other:?}"),
    }
    let rows =
        texts(&mut c, "SELECT typname, typtype::text FROM pg_type WHERE typname IN ('mood', '_mood', 'address', 'posint') ORDER BY 1");
    let rows: Vec<(String, String)> =
        rows.into_iter().map(|r| (r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default())).collect();
    assert_eq!(
        rows,
        [("_mood".into(), "b".into()), ("address".into(), "c".into()), ("mood".into(), "e".into()), ("posint".into(), "d".into())]
    );
    c.batch_execute("CREATE TABLE p (m mood)").expect("table");
    assert_eq!(
        texts(&mut c, "SELECT data_type, udt_schema, udt_name FROM information_schema.columns WHERE table_name = 'p'"),
        vec![vec![Some("USER-DEFINED".to_owned()), Some("public".to_owned()), Some("mood".to_owned())]]
    );
}

/// A long domain's implicit constraint names keep their labels (`_check`, `_check1`,
/// `_not_null`), as Postgres' ChooseConstraintName does.
#[test]
fn long_domain_constraint_names() {
    let (_db, mut c) = setup();
    let d = "d".repeat(63);
    c.batch_execute(&format!("CREATE DOMAIN {d} AS int NOT NULL CHECK (VALUE > 0) CHECK (VALUE < 100)")).expect("create");
    let mut got: Vec<String> = texts(&mut c, &format!("SELECT conname FROM pg_constraint WHERE contypid = '{d}'::regtype"))
        .into_iter()
        .map(|mut r| r.remove(0).unwrap_or_default())
        .collect();
    got.sort();
    assert_eq!(got, [format!("{}_not_null", &d[..54]), format!("{}_check1", &d[..56]), format!("{}_check", &d[..57])]);
    // The NOT NULL constraint can be dropped by that name.
    c.batch_execute(&format!("ALTER DOMAIN {d} DROP CONSTRAINT {}_not_null", &d[..54])).expect("drop not null");
}

/// Rows of `sql`, each row's columns joined with `|` (NULL as `NULL`).
fn rows(c: &mut postgres::Client, sql: &str) -> Vec<String> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect::<Vec<_>>().join("|")).collect()
}

#[test]
fn domain_default_is_followed_by_constraints() {
    // DEFAULT takes a b_expr: `DEFAULT 1 NOT NULL` is a default and a NOT NULL constraint.
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN d1 AS integer DEFAULT 1 NOT NULL; \
         CREATE DOMAIN d2 AS integer DEFAULT 1 NULL; \
         CREATE DOMAIN d3 AS integer DEFAULT 1 CHECK (VALUE > 0); \
         CREATE DOMAIN d4 AS text DEFAULT 'x' COLLATE \"C\"; \
         CREATE DOMAIN d5 AS integer DEFAULT 1 + 2 NOT NULL CHECK (VALUE > 0)",
    )
    .expect("create domains");
    assert_eq!(
        rows(
            &mut c,
            "SELECT typname, typnotnull::text, typdefault, pg_get_expr(typdefaultbin, 0), typcollation::int FROM pg_type \
             WHERE typname IN ('d1', 'd2', 'd3', 'd4', 'd5') ORDER BY 1"
        ),
        vec!["d1|true|1|1|0", "d2|false|1|1|0", "d3|false|1|1|0", "d4|false|'x'::text|'x'::text|950", "d5|true|(1 + 2)|(1 + 2)|0"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE contypid IN ('d1'::regtype, 'd3'::regtype, 'd5'::regtype) ORDER BY 1"
        ),
        vec!["d1_not_null|NOT NULL", "d3_check|CHECK ((VALUE > 0))", "d5_check|CHECK ((VALUE > 0))", "d5_not_null|NOT NULL"]
    );
    let e = expect_code(c.simple_query("CREATE DOMAIN d6 AS integer DEFAULT 1 DEFAULT 2"), "42601");
    assert_eq!(message(&e), "multiple default expressions");
    let e = expect_code(c.simple_query("CREATE DOMAIN d6 AS text COLLATE \"C\" COLLATE \"POSIX\""), "42601");
    assert_eq!(message(&e), "multiple COLLATE clauses not allowed");
}

#[test]
fn domain_default_has_a_node_tree() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE DOMAIN d AS integer DEFAULT 2").expect("create");
    let q = "SELECT coalesce(typdefault, 'NULL'), coalesce(pg_get_expr(typdefaultbin, 0), 'NULL') FROM pg_type WHERE typname = 'd'";
    assert_eq!(rows(&mut c, q), vec!["2|2"]);
    c.batch_execute("ALTER DOMAIN d SET DEFAULT 3 + 4").expect("set default");
    assert_eq!(rows(&mut c, q), vec!["(3 + 4)|(3 + 4)"]);
    c.batch_execute("ALTER DOMAIN d DROP DEFAULT").expect("drop default");
    assert_eq!(rows(&mut c, q), vec!["NULL|NULL"]);
}

#[test]
fn domain_over_a_domain_copies_its_default() {
    // DefineDomain copies the base domain's default when the new domain has none of its own;
    // later changes to the base's default do not reach the copy.
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN a AS integer DEFAULT 1; \
         CREATE DOMAIN b AS a; \
         CREATE DOMAIN c AS a DEFAULT 5; \
         ALTER DOMAIN a SET DEFAULT 9; \
         CREATE TABLE t (id int, x b, y c); \
         INSERT INTO t (id) VALUES (1)",
    )
    .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT typname, typdefault, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname IN ('a', 'b', 'c') ORDER BY 1"),
        vec!["a|9|9", "b|1|1", "c|5|5"]
    );
    assert_eq!(
        rows(&mut c, "SELECT domain_name, domain_default FROM information_schema.domains WHERE domain_name IN ('a', 'b', 'c') ORDER BY 1"),
        vec!["a|9", "b|1", "c|5"]
    );
    assert_eq!(rows(&mut c, "SELECT x, y FROM t"), vec!["1|5"]);
}

#[test]
fn not_valid_domain_check_until_validated() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE DOMAIN d AS integer; ALTER DOMAIN d ADD CONSTRAINT c1 CHECK (VALUE > 0) NOT VALID").expect("setup");
    let q = "SELECT convalidated::text, pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'c1'";
    assert_eq!(rows(&mut c, q), vec!["false|CHECK ((VALUE > 0)) NOT VALID"]);
    c.batch_execute("ALTER DOMAIN d VALIDATE CONSTRAINT c1").expect("validate");
    assert_eq!(rows(&mut c, q), vec!["true|CHECK ((VALUE > 0))"]);
}

#[test]
fn array_domains_keep_the_element_typmod() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN na AS numeric(10,2)[]; \
         CREATE DOMAIN va AS varchar(5)[] DEFAULT ARRAY['ab']; \
         CREATE DOMAIN n1 AS numeric(10,2); \
         CREATE DOMAIN i2 AS integer[][]",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT typname, typtypmod, format_type(typbasetype, typtypmod), typndims FROM pg_type \
             WHERE typname IN ('na', 'va', 'n1', 'i2') ORDER BY 1"
        ),
        vec!["i2|-1|integer[]|2", "n1|655366|numeric(10,2)|0", "na|655366|numeric(10,2)[]|1", "va|9|character varying(5)[]|1"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT domain_name, data_type, coalesce(numeric_precision::text, 'NULL'), udt_name, coalesce(domain_default, 'NULL') \
             FROM information_schema.domains WHERE domain_name IN ('na', 'va', 'n1') ORDER BY 1"
        ),
        vec!["n1|numeric|10|numeric|NULL", "na|numeric[]|NULL|_numeric|NULL", "va|character varying[]|NULL|_varchar|ARRAY['ab'::text]"]
    );
}

#[test]
fn domain_and_composite_attribute_collations() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN tc AS text COLLATE \"C\"; \
         CREATE DOMAIN tc2 AS tc; \
         CREATE DOMAIN tc3 AS tc COLLATE \"POSIX\"; \
         CREATE DOMAIN tu AS text COLLATE ucs_basic; \
         CREATE DOMAIN td AS text; \
         CREATE DOMAIN ti AS integer; \
         CREATE TYPE p AS (y text COLLATE \"C\", z text, w int, v varchar(3) COLLATE \"POSIX\", u tc); \
         CREATE TABLE t (v tc, w text, x text COLLATE \"POSIX\")",
    )
    .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT typname, typcollation::int FROM pg_type WHERE typname IN ('tc', 'tc2', 'tc3', 'tu', 'td', 'ti') ORDER BY 1"),
        vec!["tc|950", "tc2|950", "tc3|951", "td|100", "ti|0", "tu|962"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT attname, attcollation::int FROM pg_attribute WHERE attrelid = (SELECT typrelid FROM pg_type WHERE typname = 'p') ORDER BY attnum"
        ),
        vec!["y|950", "z|100", "w|0", "v|951", "u|950"]
    );
    assert_eq!(
        rows(&mut c, "SELECT attname, attcollation::int FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 0 ORDER BY attnum"),
        vec!["v|950", "w|100", "x|951"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT domain_name, coalesce(collation_name, 'NULL') FROM information_schema.domains \
             WHERE domain_name IN ('tc', 'tc3', 'td') ORDER BY 1"
        ),
        vec!["tc|C", "tc3|POSIX", "td|NULL"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT column_name, coalesce(collation_name, 'NULL') FROM information_schema.columns WHERE table_name = 't' ORDER BY ordinal_position"
        ),
        vec!["v|C", "w|NULL", "x|POSIX"]
    );
    c.batch_execute("INSERT INTO t (v) VALUES ('b'), ('B'), ('a'), ('A')").expect("insert");
    assert_eq!(rows(&mut c, "SELECT string_agg(v, ',' ORDER BY v) FROM t"), vec!["A,B,a,b"]);
    let e = expect_code(c.simple_query("CREATE DOMAIN bad AS integer COLLATE \"C\""), "42804");
    assert_eq!(message(&e), "collations are not supported by type integer");
    let e = expect_code(c.simple_query("CREATE TYPE bad AS (i int COLLATE \"C\")"), "42804");
    assert_eq!(message(&e), "collations are not supported by type integer");
    let e = expect_code(c.simple_query("CREATE DOMAIN bad AS text COLLATE nosuch"), "42704");
    assert_eq!(message(&e), "collation \"nosuch\" for encoding \"UTF8\" does not exist");
}

#[test]
fn domain_default_over_enum_in_another_schema_deparses_base_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE TYPE app.mood AS ENUM ('sad', 'happy'); \
         CREATE DOMAIN public.a_mood AS app.mood DEFAULT 'sad'; \
         CREATE DOMAIN public.b_mood AS public.a_mood; \
         SET search_path = pg_catalog",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT typname, typdefault, pg_get_expr(typdefaultbin, 0) FROM pg_type \
             WHERE typname IN ('a_mood', 'b_mood') ORDER BY 1"
        ),
        vec!["a_mood|'sad'::app.mood|'sad'::app.mood", "b_mood|'sad'::app.mood|'sad'::app.mood"]
    );
}

#[test]
fn alter_domain_default_over_enum_deparses_base_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE TYPE app.mood AS ENUM ('sad', 'happy'); \
         CREATE DOMAIN public.a_mood AS app.mood DEFAULT 'sad'; \
         CREATE DOMAIN public.b_mood AS public.a_mood; \
         ALTER DOMAIN public.a_mood SET DEFAULT 'happy'; \
         SET search_path = pg_catalog",
    )
    .expect("setup");
    let q = "SELECT typname, typdefault, pg_get_expr(typdefaultbin, 0) FROM pg_type \
             WHERE typname IN ('a_mood', 'b_mood') ORDER BY 1";
    // A domain over a domain keeps the default copied at creation when its base changes.
    assert_eq!(rows(&mut c, q), vec!["a_mood|'happy'::app.mood|'happy'::app.mood", "b_mood|'sad'::app.mood|'sad'::app.mood"]);
    c.batch_execute("ALTER DOMAIN public.b_mood SET DEFAULT 'happy'").expect("alter");
    assert_eq!(rows(&mut c, q), vec!["a_mood|'happy'::app.mood|'happy'::app.mood", "b_mood|'happy'::app.mood|'happy'::app.mood"]);
}

#[test]
fn domain_default_over_enum_on_search_path_is_unqualified() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE mood AS ENUM ('sad', 'happy'); CREATE DOMAIN d AS mood DEFAULT 'sad'").expect("setup");
    let q = "SELECT typdefault, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname = 'd'";
    assert_eq!(rows(&mut c, q), vec!["'sad'::mood|'sad'::mood"]);
    c.batch_execute("SET search_path = pg_catalog").expect("set path");
    // typdefault is stored text written under the creation search_path; only typdefaultbin
    // deparses under the reading session's search_path.
    assert_eq!(rows(&mut c, q), vec!["'sad'::mood|'sad'::public.mood"]);
    assert_eq!(rows(&mut c, "SELECT domain_default FROM information_schema.domains WHERE domain_name = 'd'"), vec!["'sad'::mood"]);
}

#[test]
fn domain_default_text_follows_the_setting_search_path() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE TYPE app.mood AS ENUM ('sad', 'happy'); \
         SET search_path = app; \
         CREATE DOMAIN app.d AS mood DEFAULT 'sad'; \
         SET search_path = pg_catalog",
    )
    .expect("setup");
    let q = "SELECT typname, typdefault, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname = 'd'";
    assert_eq!(rows(&mut c, q), vec!["d|'sad'::mood|'sad'::app.mood"]);
    assert_eq!(
        rows(&mut c, "SELECT domain_name, domain_default FROM information_schema.domains WHERE domain_name = 'd'"),
        vec!["d|'sad'::mood"]
    );

    // ALTER DOMAIN SET DEFAULT stores text under the ALTER session's search_path.
    c.batch_execute("SET search_path = app; ALTER DOMAIN app.d SET DEFAULT 'happy'; SET search_path = pg_catalog").expect("set default");
    assert_eq!(rows(&mut c, q), vec!["d|'happy'::mood|'happy'::app.mood"]);
    assert_eq!(
        rows(&mut c, "SELECT domain_name, domain_default FROM information_schema.domains WHERE domain_name = 'd'"),
        vec!["d|'happy'::mood"]
    );
    c.batch_execute("SET search_path = public; ALTER DOMAIN app.d SET DEFAULT 'sad'; SET search_path = pg_catalog").expect("set default");
    assert_eq!(rows(&mut c, q), vec!["d|'sad'::app.mood|'sad'::app.mood"]);
    assert_eq!(
        rows(&mut c, "SELECT domain_name, domain_default FROM information_schema.domains WHERE domain_name = 'd'"),
        vec!["d|'sad'::app.mood"]
    );

    c.batch_execute("ALTER DOMAIN app.d DROP DEFAULT").expect("drop default");
    assert_eq!(rows(&mut c, q), vec!["d|NULL|NULL"]);
    assert_eq!(rows(&mut c, "SELECT typdefaultbin IS NULL FROM pg_type WHERE typname = 'd'"), vec!["t"]);
    assert_eq!(rows(&mut c, "SELECT domain_name, domain_default FROM information_schema.domains WHERE domain_name = 'd'"), vec!["d|NULL"]);
}

#[test]
fn domain_over_domain_copies_stored_default_text() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('sad', 'happy'); \
         CREATE DOMAIN d_base AS mood DEFAULT 'sad'; \
         CREATE DOMAIN d_copy AS d_base; \
         CREATE SCHEMA other; \
         SET search_path = other; \
         CREATE DOMAIN other.d_copy2 AS public.d_base; \
         SET search_path = pg_catalog",
    )
    .expect("setup");
    // The copy carries the base's stored typdefault text, not text reformatted under the
    // copy's creation search_path; typdefaultbin still deparses under the reading path.
    assert_eq!(
        rows(
            &mut c,
            "SELECT typname, typdefault, pg_get_expr(typdefaultbin, 0) FROM pg_type \
             WHERE typname IN ('d_base', 'd_copy', 'd_copy2') ORDER BY 1"
        ),
        vec!["d_base|'sad'::mood|'sad'::public.mood", "d_copy|'sad'::mood|'sad'::public.mood", "d_copy2|'sad'::mood|'sad'::public.mood",]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT domain_name, domain_default FROM information_schema.domains \
             WHERE domain_name IN ('d_base', 'd_copy', 'd_copy2') ORDER BY 1"
        ),
        vec!["d_base|'sad'::mood", "d_copy|'sad'::mood", "d_copy2|'sad'::mood"]
    );
}

#[test]
fn domain_default_text_stays_stale_across_renames_and_moves() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('sad', 'happy'); \
         CREATE DOMAIN d AS mood DEFAULT 'sad'; \
         ALTER DOMAIN d RENAME TO d2; \
         CREATE SCHEMA app; \
         ALTER DOMAIN d2 SET SCHEMA app; \
         SET search_path = pg_catalog",
    )
    .expect("setup");
    let q = "SELECT typname, typdefault, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname = 'd2'";
    assert_eq!(rows(&mut c, q), vec!["d2|'sad'::mood|'sad'::public.mood"]);
    assert_eq!(
        rows(&mut c, "SELECT domain_name, domain_default FROM information_schema.domains WHERE domain_name = 'd2'"),
        vec!["d2|'sad'::mood"]
    );
    c.batch_execute("SET search_path = public; ALTER TYPE mood RENAME TO feeling").expect("rename type");
    assert_eq!(rows(&mut c, q), vec!["d2|'sad'::mood|'sad'::feeling"]);
    assert_eq!(
        rows(&mut c, "SELECT domain_name, domain_default FROM information_schema.domains WHERE domain_name = 'd2'"),
        vec!["d2|'sad'::mood"]
    );
}

/// Explicit casts to a renamed type deparse with the new name, as Postgres stores expressions
/// by type OID. Covers table defaults (with and without the cast), CHECK constraints, index
/// expressions, domain defaults/checks, views and composite-valued defaults.
#[test]
fn renamed_type_in_stored_expressions_deparses_new_name() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('sad', 'ok'); \
         CREATE TABLE people (id integer, mood mood DEFAULT 'ok'::mood); \
         CREATE TABLE people2 (id integer, mood mood DEFAULT 'ok'); \
         ALTER TABLE people ADD CONSTRAINT people_chk CHECK (mood = 'ok'::mood); \
         ALTER TABLE people2 ADD CONSTRAINT people2_chk CHECK (mood <> 'sad'::mood); \
         CREATE INDEX people_mood_idx ON people ((mood::mood)); \
         CREATE DOMAIN happy AS mood DEFAULT 'ok'::mood CHECK (VALUE = 'ok'::mood); \
         CREATE DOMAIN happy2 AS mood DEFAULT 'ok'; \
         CREATE TABLE t (m mood DEFAULT 'ok'::mood, a mood[] DEFAULT ARRAY['ok'::mood]); \
         CREATE TYPE comp AS (a mood, b integer); \
         CREATE TABLE comp_t (c comp DEFAULT ROW('ok'::mood, 1)); \
         CREATE VIEW v AS SELECT 'ok'::mood AS m; \
         CREATE VIEW v2 AS SELECT 'ok'::mood::text AS t; \
         CREATE FUNCTION f(m mood) RETURNS mood LANGUAGE sql AS 'SELECT m'; \
         ALTER TYPE mood RENAME TO feeling",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT adrelid::regclass::text, pg_get_expr(adbin, adrelid) FROM pg_attrdef \
             WHERE adrelid IN ('people'::regclass, 'people2'::regclass, 't'::regclass, 'comp_t'::regclass) \
             ORDER BY 1, 2"
        ),
        vec!["comp_t|ROW('ok'::feeling, 1)", "people|'ok'::feeling", "people2|'ok'::feeling", "t|'ok'::feeling", "t|ARRAY['ok'::feeling]",]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conname IN ('people_chk', 'people2_chk', 'happy_check') ORDER BY 1"
        ),
        vec![
            "happy_check|CHECK ((VALUE = 'ok'::feeling))",
            "people2_chk|CHECK ((mood <> 'sad'::feeling))",
            "people_chk|CHECK ((mood = 'ok'::feeling))",
        ]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_indexdef('people_mood_idx'::regclass)"),
        vec!["CREATE INDEX people_mood_idx ON public.people USING btree (mood)"]
    );
    assert_eq!(
        rows(&mut c, "SELECT typname, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname IN ('happy', 'happy2') ORDER BY 1"),
        vec!["happy|'ok'::feeling", "happy2|'ok'::feeling"]
    );
    assert_eq!(
        rows(&mut c, "SELECT relname, pg_get_viewdef(oid) FROM pg_class WHERE relname IN ('v', 'v2') ORDER BY 1"),
        vec!["v| SELECT 'ok'::feeling AS m;", "v2| SELECT ('ok'::feeling)::text AS t;"]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_function_identity_arguments('f'::regproc), pg_get_function_result('f'::regproc)"),
        vec!["m feeling|feeling"]
    );
}

/// A renamed type that lives outside the search path prints schema-qualified, like Postgres'
/// OID-based ruleutils output.
#[test]
fn renamed_type_in_schema_deparses_qualified_new_name() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE TYPE app.mood AS ENUM ('sad', 'ok'); \
         CREATE TABLE app.people (m app.mood DEFAULT 'ok'::app.mood); \
         CREATE VIEW app.v AS SELECT 'ok'::app.mood AS m; \
         CREATE TYPE public.other AS ENUM ('x'); \
         CREATE TABLE t (o public.other DEFAULT 'x'::public.other); \
         ALTER TYPE app.mood RENAME TO feeling; \
         ALTER TYPE public.other RENAME TO another",
    )
    .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT adrelid::regclass::text, pg_get_expr(adbin, adrelid) FROM pg_attrdef ORDER BY 1"),
        vec!["app.people|'ok'::app.feeling", "t|'x'::another"]
    );
    assert_eq!(rows(&mut c, "SELECT pg_get_viewdef('app.v'::regclass)"), vec![" SELECT 'ok'::app.feeling AS m;"]);
}

/// Stored expressions keep the type they resolved to at creation even when the search path at
/// ALTER TYPE time is different or shadowed by another schema's same-named type.
#[test]
fn renamed_type_references_are_independent_of_later_search_path() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE TYPE app.mood AS ENUM ('sad', 'ok'); \
         CREATE TYPE public.mood AS ENUM ('x', 'y'); \
         SET search_path = public; \
         CREATE TABLE public.t_shadow (m public.mood DEFAULT 'y'::mood); \
         CREATE TABLE public.t_app (m app.mood DEFAULT 'ok'::app.mood); \
         CREATE TABLE public.t_both (a public.mood DEFAULT 'y'::public.mood, b app.mood DEFAULT 'ok'::app.mood); \
         CREATE VIEW public.v_shadow AS SELECT 'y'::mood AS m; \
         CREATE VIEW public.v_app AS SELECT 'ok'::app.mood AS m; \
         SET search_path = app, public; \
         CREATE TABLE app.t_unqual (m mood DEFAULT 'ok'::mood); \
         CREATE VIEW app.v_unqual AS SELECT 'ok'::mood AS m; \
         CREATE INDEX t_unqual_idx ON app.t_unqual ((m::mood)); \
         CREATE DOMAIN app.happy AS app.mood DEFAULT 'ok'::mood CHECK (VALUE = 'ok'::mood); \
         CREATE TYPE app.comp AS (a app.mood, b integer); \
         CREATE TABLE app.comp_t (c app.comp DEFAULT ROW('ok'::mood, 1)); \
         CREATE FUNCTION app.f(m mood) RETURNS mood LANGUAGE sql AS 'SELECT m'; \
         CREATE FUNCTION app.fd(x mood DEFAULT 'ok'::mood) RETURNS mood LANGUAGE sql AS 'SELECT x'; \
         CREATE FUNCTION public.trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
         CREATE TABLE app.trig_t (m app.mood); \
         CREATE TRIGGER tr BEFORE INSERT ON app.trig_t FOR EACH ROW WHEN (NEW.m = 'ok'::mood) EXECUTE FUNCTION public.trg(); \
         SET search_path = pg_catalog; \
         ALTER TYPE app.mood RENAME TO feeling; \
         ALTER DOMAIN app.happy RENAME TO joyous",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT adrelid::regclass::text, pg_get_expr(adbin, adrelid) FROM pg_attrdef \
             WHERE adrelid IN ('public.t_shadow'::regclass, 'public.t_app'::regclass, 'public.t_both'::regclass, \
                               'app.t_unqual'::regclass, 'app.comp_t'::regclass) \
             ORDER BY 1, 2"
        ),
        vec![
            "app.comp_t|ROW('ok'::app.feeling, 1)",
            "app.t_unqual|'ok'::app.feeling",
            "public.t_app|'ok'::app.feeling",
            "public.t_both|'ok'::app.feeling",
            "public.t_both|'y'::public.mood",
            "public.t_shadow|'y'::public.mood",
        ]
    );
    assert_eq!(
        rows(&mut c, "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'happy_check'"),
        vec!["happy_check|CHECK ((VALUE = 'ok'::app.feeling))"]
    );
    assert_eq!(
        rows(&mut c, "SELECT typname, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname = 'joyous'"),
        vec!["joyous|'ok'::app.feeling"]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_indexdef('app.t_unqual_idx'::regclass)"),
        vec!["CREATE INDEX t_unqual_idx ON app.t_unqual USING btree (m)"]
    );
    assert_eq!(
        rows(&mut c, "SELECT relname, pg_get_viewdef(oid) FROM pg_class WHERE relname IN ('v_shadow', 'v_app', 'v_unqual') ORDER BY 1"),
        vec![
            "v_app| SELECT 'ok'::app.feeling AS m;",
            "v_shadow| SELECT 'y'::public.mood AS m;",
            "v_unqual| SELECT 'ok'::app.feeling AS m;",
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT proname, pg_get_function_identity_arguments(oid), pg_get_function_result(oid), pg_get_function_arguments(oid) \
             FROM pg_proc WHERE proname IN ('f', 'fd') ORDER BY 1"
        ),
        vec!["f|m app.feeling|app.feeling|m app.feeling", "fd|x app.feeling|app.feeling|x app.feeling DEFAULT 'ok'::app.feeling",]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'tr'"),
        vec!["CREATE TRIGGER tr BEFORE INSERT ON app.trig_t FOR EACH ROW WHEN ((new.m = 'ok'::app.feeling)) EXECUTE FUNCTION public.trg()"]
    );
}

/// ALTER TYPE / DOMAIN / TABLE SET SCHEMA, ALTER SCHEMA RENAME and table renames follow
/// every canonicalized type reference (including table row types) in stored expressions.
#[test]
fn schema_moves_and_renames_update_canonical_type_names() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE TYPE app.mood AS ENUM ('sad', 'ok'); \
         CREATE DOMAIN app.happy AS app.mood DEFAULT 'ok'::app.mood CHECK (VALUE = 'ok'::app.mood); \
         CREATE TABLE app.base (id int, m app.mood DEFAULT 'ok'::app.mood); \
         ALTER TABLE app.base ADD CONSTRAINT chk CHECK (m = 'ok'::app.mood); \
         CREATE INDEX base_m_idx ON app.base ((m::app.mood)); \
         CREATE VIEW app.v AS SELECT 'ok'::app.mood AS m; \
         CREATE FUNCTION app.f(m app.mood DEFAULT 'ok'::app.mood) RETURNS app.mood LANGUAGE sql AS 'SELECT m'; \
         CREATE FUNCTION app.trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
         CREATE TABLE app.trig_t (m app.mood); \
         CREATE TRIGGER tr BEFORE INSERT ON app.trig_t FOR EACH ROW WHEN (NEW.m = 'ok'::app.mood) EXECUTE FUNCTION app.trg(); \
         CREATE TABLE app.rt (a int, b text); \
         CREATE VIEW app.v_rt AS SELECT NULL::app.rt AS r; \
         CREATE TABLE app.rt_app (a int); \
         CREATE VIEW app.v_rt_app AS SELECT NULL::app.rt_app AS r; \
         ALTER TYPE app.mood SET SCHEMA public; \
         ALTER DOMAIN app.happy SET SCHEMA public; \
         ALTER TABLE app.rt SET SCHEMA public",
    )
    .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT adrelid::regclass::text, pg_get_expr(adbin, adrelid) FROM pg_attrdef ORDER BY 1"),
        vec!["app.base|'ok'::mood"]
    );
    assert_eq!(
        rows(&mut c, "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE conname IN ('chk', 'happy_check') ORDER BY 1"),
        vec!["chk|CHECK ((m = 'ok'::mood))", "happy_check|CHECK ((VALUE = 'ok'::mood))"]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_indexdef('app.base_m_idx'::regclass)"),
        vec!["CREATE INDEX base_m_idx ON app.base USING btree (m)"]
    );
    assert_eq!(
        rows(&mut c, "SELECT relname, pg_get_viewdef(oid) FROM pg_class WHERE relname IN ('v', 'v_rt', 'v_rt_app') ORDER BY 1"),
        vec!["v| SELECT 'ok'::mood AS m;", "v_rt| SELECT NULL::rt AS r;", "v_rt_app| SELECT NULL::app.rt_app AS r;"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT proname, pg_get_function_identity_arguments(oid), pg_get_function_result(oid), pg_get_function_arguments(oid) \
             FROM pg_proc WHERE proname = 'f'"
        ),
        vec!["f|m mood|mood|m mood DEFAULT 'ok'::mood"]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'tr'"),
        vec!["CREATE TRIGGER tr BEFORE INSERT ON app.trig_t FOR EACH ROW WHEN ((new.m = 'ok'::mood)) EXECUTE FUNCTION app.trg()"]
    );
    assert_eq!(
        rows(&mut c, "SELECT typname, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname = 'happy'"),
        vec!["happy|'ok'::mood"]
    );
    c.batch_execute("INSERT INTO app.base (id) VALUES (1); INSERT INTO app.trig_t VALUES ('ok')").expect("execute after move");
    assert_eq!(rows(&mut c, "SELECT id, m FROM app.base"), vec!["1|ok"]);

    c.batch_execute("ALTER SCHEMA app RENAME TO app2; SET search_path = pg_catalog").expect("rename schema");
    assert_eq!(
        rows(&mut c, "SELECT adrelid::regclass::text, pg_get_expr(adbin, adrelid) FROM pg_attrdef ORDER BY 1"),
        vec!["app2.base|'ok'::public.mood"]
    );
    assert_eq!(
        rows(&mut c, "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE conname IN ('chk', 'happy_check') ORDER BY 1"),
        vec!["chk|CHECK ((m = 'ok'::public.mood))", "happy_check|CHECK ((VALUE = 'ok'::public.mood))"]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_indexdef('app2.base_m_idx'::regclass)"),
        vec!["CREATE INDEX base_m_idx ON app2.base USING btree (m)"]
    );
    assert_eq!(
        rows(&mut c, "SELECT relname, pg_get_viewdef(oid) FROM pg_class WHERE relname IN ('v', 'v_rt', 'v_rt_app') ORDER BY 1"),
        vec!["v| SELECT 'ok'::public.mood AS m;", "v_rt| SELECT NULL::public.rt AS r;", "v_rt_app| SELECT NULL::app2.rt_app AS r;"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT proname, pg_get_function_identity_arguments(oid), pg_get_function_result(oid), pg_get_function_arguments(oid) \
             FROM pg_proc WHERE proname = 'f'"
        ),
        vec!["f|m public.mood|public.mood|m public.mood DEFAULT 'ok'::public.mood"]
    );
    assert_eq!(
        rows(&mut c, "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'tr'"),
        vec!["CREATE TRIGGER tr BEFORE INSERT ON app2.trig_t FOR EACH ROW WHEN ((new.m = 'ok'::public.mood)) EXECUTE FUNCTION app2.trg()"]
    );
    assert_eq!(
        rows(&mut c, "SELECT typname, pg_get_expr(typdefaultbin, 0) FROM pg_type WHERE typname = 'happy'"),
        vec!["happy|'ok'::public.mood"]
    );
    c.batch_execute("INSERT INTO app2.base (id) VALUES (2); INSERT INTO app2.trig_t VALUES ('ok')").expect("execute after rename");
    assert_eq!(rows(&mut c, "SELECT id, m FROM app2.base ORDER BY id"), vec!["1|ok", "2|ok"]);
    c.batch_execute("ALTER TABLE public.rt RENAME TO rt2").expect("rename row type");
    assert_eq!(rows(&mut c, "SELECT pg_get_viewdef('app2.v_rt'::regclass)"), vec![" SELECT NULL::public.rt2 AS r;"]);
}

/// Trigger WHEN conditions follow column renames and block DROP COLUMN without CASCADE.
#[test]
fn trigger_when_tracks_column_renames_and_drops() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE log (n int); \
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (1); RETURN NEW; END $$; \
         CREATE TABLE t (a int, b int); \
         CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.a > 0) EXECUTE FUNCTION f(); \
         ALTER TABLE t RENAME COLUMN a TO a2",
    )
    .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'tr'"),
        vec!["CREATE TRIGGER tr BEFORE INSERT ON public.t FOR EACH ROW WHEN ((new.a2 > 0)) EXECUTE FUNCTION f()"]
    );
    c.batch_execute("INSERT INTO t VALUES (0, 1), (5, 2)").expect("insert after rename");
    assert_eq!(rows(&mut c, "SELECT n FROM log"), vec!["1"]);
    let e = expect_code(c.simple_query("ALTER TABLE t DROP COLUMN a2"), "2BP01");
    assert_eq!(message(&e), "cannot drop column a2 of table t because other objects depend on it");
    assert_eq!(detail(&e).as_deref(), Some("trigger tr on table t depends on column a2 of table t"));
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    c.batch_execute("ALTER TABLE t DROP COLUMN a2 CASCADE").expect("drop cascade");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_trigger WHERE tgrelid = 't'::regclass"), vec!["0"]);
}

/// ALTER DOMAIN RENAME updates type references and signatures that depend on the domain.
#[test]
fn altered_domain_rename_updates_type_references() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE DOMAIN app.happy AS integer DEFAULT 1 CHECK (VALUE > 0); \
         CREATE DOMAIN app.outer_d AS app.happy; \
         CREATE FUNCTION app.fd(x app.happy DEFAULT 2) RETURNS app.happy LANGUAGE sql AS 'SELECT x'; \
         SET search_path = pg_catalog; \
         ALTER DOMAIN app.happy RENAME TO joyous",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT proname, pg_get_function_identity_arguments(oid), pg_get_function_result(oid), pg_get_function_arguments(oid) \
             FROM pg_proc WHERE proname = 'fd'"
        ),
        vec!["fd|x app.joyous|app.joyous|x app.joyous DEFAULT 2"]
    );
    assert_eq!(
        rows(&mut c, "SELECT typname, format_type(typbasetype, typtypmod) FROM pg_type WHERE typname = 'outer_d'"),
        vec!["outer_d|app.joyous"]
    );
    assert_eq!(
        rows(&mut c, "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid = 'app.joyous'::regtype ORDER BY 1"),
        vec!["happy_check|CHECK ((VALUE > 0))"]
    );
}

/// Domain constraints cannot be marked NO INHERIT (Postgres' wording, SQLSTATE and position).
#[test]
fn domain_no_inherit_errors() {
    let (_db, mut c) = setup();
    let pos = |e: &postgres::Error| match e.as_db_error().and_then(|d| d.position()) {
        Some(postgres::error::ErrorPosition::Original(p)) => Some(*p),
        _ => None,
    };
    let e = expect_code(c.batch_execute("CREATE DOMAIN d1 AS int CHECK (VALUE > 0) NO INHERIT"), "42P17");
    assert_eq!(message(&e), "check constraints for domains cannot be marked NO INHERIT");
    assert_eq!(pos(&e), Some(25));
    let e = expect_code(c.batch_execute("CREATE DOMAIN d2 AS int CONSTRAINT c CHECK (VALUE > 0) NO INHERIT"), "42P17");
    assert_eq!(message(&e), "check constraints for domains cannot be marked NO INHERIT");
    assert_eq!(pos(&e), Some(25));
    let e = expect_code(c.batch_execute("CREATE DOMAIN d3 AS int NOT NULL NO INHERIT"), "42P17");
    assert_eq!(message(&e), "not-null constraints for domains cannot be marked NO INHERIT");
    assert_eq!(pos(&e), Some(25));
    let e = expect_code(c.batch_execute("CREATE DOMAIN d4 AS int CONSTRAINT nn NOT NULL NO INHERIT"), "42P17");
    assert_eq!(message(&e), "not-null constraints for domains cannot be marked NO INHERIT");
    assert_eq!(pos(&e), Some(25));
    let e = expect_code(c.batch_execute("CREATE DOMAIN d5 AS int NO INHERIT"), "42601");
    assert_eq!(message(&e), "syntax error at or near \"NO\"");
    assert_eq!(pos(&e), Some(25));
    let e = expect_code(c.batch_execute("CREATE DOMAIN d6 AS int NULL NO INHERIT"), "42601");
    assert_eq!(message(&e), "syntax error at or near \"NO\"");
    assert_eq!(pos(&e), Some(30));

    c.batch_execute("CREATE DOMAIN d AS int").expect("domain");
    let e = expect_code(c.batch_execute("ALTER DOMAIN d ADD CONSTRAINT c NOT NULL NO INHERIT"), "0A000");
    assert_eq!(message(&e), "NOT NULL constraints cannot be marked NO INHERIT");
    assert_eq!(pos(&e), Some(42));
    let e = expect_code(c.batch_execute("ALTER DOMAIN d ADD NOT NULL NO INHERIT"), "0A000");
    assert_eq!(message(&e), "NOT NULL constraints cannot be marked NO INHERIT");
    assert_eq!(pos(&e), Some(29));
    let e = expect_code(c.batch_execute("ALTER DOMAIN d ADD CONSTRAINT c NOT NULL NOT VALID"), "0A000");
    assert_eq!(message(&e), "NOT NULL constraints cannot be marked NOT VALID");
    assert_eq!(pos(&e), Some(42));
    // CHECK constraints accept NO INHERIT and ignore it (domains have no inheritance).
    c.batch_execute(
        "ALTER DOMAIN d ADD CONSTRAINT c1 CHECK (VALUE > 0) NO INHERIT;
         ALTER DOMAIN d ADD CONSTRAINT c2 CHECK (VALUE > 0) NOT VALID NO INHERIT;
         ALTER DOMAIN d ADD CONSTRAINT c3 CHECK (VALUE > 0) NO INHERIT NOT VALID;",
    )
    .expect("check no inherit");
    assert_eq!(
        rows(
            &mut c,
            "SELECT conname, connoinherit::text, convalidated::text, pg_get_constraintdef(oid) FROM pg_constraint
                      WHERE contypid = 'd'::regtype ORDER BY 1"
        ),
        [
            "c1|false|true|CHECK ((VALUE > 0))",
            "c2|false|false|CHECK ((VALUE > 0)) NOT VALID",
            "c3|false|false|CHECK ((VALUE > 0)) NOT VALID",
        ]
    );
}

/// A new constraint of a domain is checked against the columns of the domains over it too.
#[test]
fn a_domain_constraint_is_checked_through_domains_over_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN d AS int; CREATE DOMAIN d2 AS d; CREATE DOMAIN d3 AS d2; CREATE TABLE t (x d3); INSERT INTO t VALUES (-1), (NULL)",
    )
    .expect("setup");
    let violates = "column \"x\" of table \"t\" contains values that violate the new constraint";
    let e = expect_code(c.batch_execute("ALTER DOMAIN d ADD CONSTRAINT pos CHECK (VALUE > 0)"), "23514");
    assert_eq!(message(&e), violates);
    let e = expect_code(c.batch_execute("ALTER DOMAIN d2 SET NOT NULL"), "23502");
    assert_eq!(message(&e), "column \"x\" of table \"t\" contains null values");
    c.batch_execute("ALTER DOMAIN d ADD CONSTRAINT pos CHECK (VALUE > 0) NOT VALID").expect("not checked");
    let e = expect_code(c.batch_execute("ALTER DOMAIN d VALIDATE CONSTRAINT pos"), "23514");
    assert_eq!(message(&e), violates);
}
