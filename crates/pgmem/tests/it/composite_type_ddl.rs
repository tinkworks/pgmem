//! `ALTER TYPE ... {ADD | DROP | ALTER | RENAME} ATTRIBUTE` on composite types, comments on the
//! attributes of composite types and on domain constraints, and `regclass` for a composite
//! type's relation. Each assertion holds on PostgreSQL 18 too.

use crate::support::{expect_code, message, setup, texts};
use postgres::Client;

/// Rows of `sql`, each row's columns joined with `|` (NULL as `NULL`).
fn rows(c: &mut Client, sql: &str) -> Vec<String> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect::<Vec<_>>().join("|")).collect()
}

fn detail(e: &postgres::Error) -> String {
    e.as_db_error().and_then(|d| d.detail().map(str::to_owned)).unwrap_or_default()
}

/// The live attributes of composite type `ty` as `name type collation`.
fn attributes(c: &mut Client, ty: &str) -> Vec<String> {
    rows(
        c,
        &format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), coalesce(co.collname, '-') \
             FROM pg_attribute a LEFT JOIN pg_collation co ON co.oid = a.attcollation \
             WHERE a.attrelid = '{ty}'::regclass AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
    )
}

#[test]
fn add_and_alter_attribute_with_collations() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int, z text)").expect("setup");
    c.batch_execute("ALTER TYPE p ADD ATTRIBUTE v text COLLATE \"C\"").expect("add collate");
    c.batch_execute("ALTER TYPE p ALTER ATTRIBUTE x TYPE bigint").expect("alter type");
    c.batch_execute("ALTER TYPE p ALTER ATTRIBUTE z SET DATA TYPE varchar(7) COLLATE \"POSIX\" CASCADE").expect("set data type");
    assert_eq!(attributes(&mut c, "p"), vec!["x|bigint|-", "z|character varying(7)|POSIX", "v|text|C"]);
    // Without COLLATE the attribute gets its type's default collation again.
    c.batch_execute("ALTER TYPE p ALTER ATTRIBUTE v TYPE text, ALTER ATTRIBUTE z TYPE int").expect("reset collation");
    assert_eq!(attributes(&mut c, "p"), vec!["x|bigint|-", "z|integer|-", "v|text|default"]);
    // A composite attribute may change to any type: no values are stored in a bare type.
    c.batch_execute("ALTER TYPE p ALTER ATTRIBUTE x TYPE int[], ALTER ATTRIBUTE z TYPE date").expect("arrays and dates");
    assert_eq!(attributes(&mut c, "p"), vec!["x|integer[]|-", "z|date|-", "v|text|default"]);

    let e = expect_code(c.simple_query("ALTER TYPE p ADD ATTRIBUTE i int COLLATE \"C\""), "42804");
    assert_eq!(message(&e), "collations are not supported by type integer");
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE v TYPE text COLLATE nosuch"), "42704");
    assert_eq!(message(&e), "collation \"nosuch\" for encoding \"UTF8\" does not exist");
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE v TYPE nosuch"), "42704");
    assert_eq!(message(&e), "type \"nosuch\" does not exist");
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE nope TYPE int"), "42703");
    assert_eq!(message(&e), "column \"nope\" of relation \"p\" does not exist");
    let e = expect_code(c.simple_query("ALTER TYPE p ADD ATTRIBUTE v int"), "42701");
    assert_eq!(message(&e), "column \"v\" of relation \"p\" already exists");
    // USING and DEFAULT are not part of the composite type grammar.
    expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE x TYPE int USING x"), "42601");
    expect_code(c.simple_query("ALTER TYPE p ADD ATTRIBUTE d int DEFAULT 1"), "42601");
    // A failed statement changes nothing.
    assert_eq!(attributes(&mut c, "p"), vec!["x|integer[]|-", "z|date|-", "v|text|default"]);
}

#[test]
fn attribute_actions_run_in_postgres_passes() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int, z int)").expect("setup");
    // Drops first, so a dropped name can be added again in the same statement.
    c.batch_execute("ALTER TYPE p ADD ATTRIBUTE a int, DROP ATTRIBUTE z, ADD ATTRIBUTE z text").expect("drop then add");
    assert_eq!(attributes(&mut c, "p"), vec!["x|integer|-", "a|integer|-", "z|text|default"]);
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE IF EXISTS nope, ADD ATTRIBUTE k int CASCADE, DROP ATTRIBUTE a RESTRICT")
        .expect("if exists");
    assert_eq!(attributes(&mut c, "p"), vec!["x|integer|-", "z|text|default", "k|integer|-"]);

    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE x TYPE text, ALTER ATTRIBUTE x TYPE int"), "0A000");
    assert_eq!(message(&e), "cannot alter type of column \"x\" twice");
    let e = expect_code(c.simple_query("ALTER TYPE p DROP ATTRIBUTE x, ALTER ATTRIBUTE x TYPE text"), "42703");
    assert_eq!(message(&e), "column \"x\" of relation \"p\" does not exist");
    let e = expect_code(c.simple_query("ALTER TYPE p ADD ATTRIBUTE y int, ALTER ATTRIBUTE y TYPE text"), "42703");
    assert_eq!(message(&e), "column \"y\" of relation \"p\" does not exist");
    let e = expect_code(c.simple_query("ALTER TYPE p ADD ATTRIBUTE y int, ADD ATTRIBUTE y int"), "42701");
    assert_eq!(message(&e), "column \"y\" of relation \"p\" already exists");
    let e = expect_code(c.simple_query("ALTER TYPE p ADD ATTRIBUTE y int, DROP ATTRIBUTE y"), "42703");
    assert_eq!(message(&e), "column \"y\" of relation \"p\" does not exist");
    assert_eq!(attributes(&mut c, "p"), vec!["x|integer|-", "z|text|default", "k|integer|-"]);
}

#[test]
fn attribute_actions_need_a_composite_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int); CREATE TYPE e AS ENUM ('a'); CREATE DOMAIN d AS int; CREATE TABLE t (a int); \
         CREATE TYPE q AS (a p)",
    )
    .expect("setup");
    for ty in ["e", "d", "nosuch"] {
        for sql in [
            format!("ALTER TYPE {ty} ADD ATTRIBUTE x int"),
            format!("ALTER TYPE {ty} DROP ATTRIBUTE x"),
            format!("ALTER TYPE {ty} ALTER ATTRIBUTE x TYPE int"),
            format!("ALTER TYPE {ty} RENAME ATTRIBUTE x TO y"),
        ] {
            let e = expect_code(c.simple_query(&sql), "42P01");
            assert_eq!(message(&e), format!("relation \"{ty}\" does not exist"), "{sql}");
        }
    }
    let e = expect_code(c.simple_query("ALTER TYPE t ADD ATTRIBUTE x int"), "42809");
    assert_eq!(message(&e), "\"t\" is not a composite type");
    // A composite type cannot contain itself, directly or through arrays and other types.
    for ty in ["p", "p[]", "q", "q[]"] {
        let e = expect_code(c.simple_query(&format!("ALTER TYPE p ADD ATTRIBUTE m {ty}")), "42P16");
        assert_eq!(message(&e), "composite type p cannot be made a member of itself");
        let e = expect_code(c.simple_query(&format!("ALTER TYPE p ALTER ATTRIBUTE x TYPE {ty}")), "42P16");
        assert_eq!(message(&e), "composite type p cannot be made a member of itself");
    }
}

#[test]
fn rename_attribute() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int, z int)").expect("setup");
    c.batch_execute("ALTER TYPE p RENAME ATTRIBUTE x TO a").expect("rename");
    c.batch_execute("ALTER TYPE p RENAME ATTRIBUTE z TO b CASCADE").expect("rename cascade");
    assert_eq!(attributes(&mut c, "p"), vec!["a|integer|-", "b|integer|-"]);
    let e = expect_code(c.simple_query("ALTER TYPE p RENAME ATTRIBUTE a TO b"), "42701");
    assert_eq!(message(&e), "column \"b\" of relation \"p\" already exists");
    let e = expect_code(c.simple_query("ALTER TYPE p RENAME ATTRIBUTE nope TO c"), "42703");
    assert_eq!(message(&e), "column \"nope\" does not exist");

    // Expressions reading the attribute follow the rename.
    c.batch_execute(
        "CREATE TABLE t (c p, CHECK ((c).a > 0), g int GENERATED ALWAYS AS ((c).b) STORED); \
         CREATE INDEX ti ON t (((c).a)); \
         INSERT INTO t (c) VALUES ((1, 2))",
    )
    .expect("table");
    c.batch_execute("ALTER TYPE p RENAME ATTRIBUTE a TO a2").expect("rename used");
    c.batch_execute("ALTER TYPE p RENAME ATTRIBUTE b TO b2").expect("rename used");
    expect_code(c.simple_query("INSERT INTO t (c) VALUES ((0, 1))"), "23514");
    c.batch_execute("INSERT INTO t (c) VALUES ((5, 6))").expect("insert");
    assert_eq!(rows(&mut c, "SELECT g, (c).a2, (c).b2 FROM t ORDER BY g"), vec!["2|1|2", "6|5|6"]);
}

/// An attribute of a function's parameter without parentheses, and `(x).*` in a policy.
#[test]
fn rename_attribute_read_by_a_body_or_policy() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (a int, b int); CREATE TABLE t (x p, e int); INSERT INTO t VALUES ((1, 2), 5); \
         CREATE FUNCTION f1(c p) RETURNS int LANGUAGE sql RETURN c.a; \
         CREATE FUNCTION f2(c p) RETURNS int LANGUAGE sql RETURN f2.c.a; \
         CREATE FUNCTION f3(c p) RETURNS int LANGUAGE sql RETURN (SELECT c.a + e FROM t); \
         CREATE FUNCTION f4(c p) RETURNS int BEGIN ATOMIC SELECT c.a; END; \
         CREATE POLICY pol ON t USING ((SELECT s.a FROM (SELECT (x).*) s) = 1); \
         ALTER TYPE p RENAME ATTRIBUTE a TO z; ALTER TYPE p RENAME ATTRIBUTE b TO a",
    )
    .expect("setup");
    assert_eq!(rows(&mut c, "SELECT f1(x), f2(x), f3(x), f4(x) FROM t"), ["1|1|6|1"]);
    let qual = "SELECT regexp_replace(pg_get_expr(polqual, polrelid), '\\s+', ' ', 'g') FROM pg_policy";
    assert_eq!(rows(&mut c, qual), ["(( SELECT s.a FROM ( SELECT (t.x).z AS a, (t.x).a AS b) s) = 1)"]);
}

#[test]
fn alter_attribute_type_is_refused_while_a_column_uses_the_type() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int, z int); CREATE TABLE t (c p); INSERT INTO t VALUES ((1, 2))").expect("setup");
    for sql in [
        "ALTER TYPE p ALTER ATTRIBUTE x TYPE bigint",
        "ALTER TYPE p ALTER ATTRIBUTE x TYPE bigint CASCADE",
        "ALTER TYPE p ALTER ATTRIBUTE x TYPE int",
    ] {
        let e = expect_code(c.simple_query(sql), "0A000");
        assert_eq!(message(&e), "cannot alter type \"p\" because column \"t.c\" uses it", "{sql}");
    }
    // The type check comes first.
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE x TYPE nosuch"), "42704");
    assert_eq!(message(&e), "type \"nosuch\" does not exist");
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE nope TYPE int"), "42703");
    assert_eq!(message(&e), "column \"nope\" of relation \"p\" does not exist");
    // The same through an array column, a domain over the type and another composite type.
    c.batch_execute("DROP TABLE t; CREATE TABLE t (c p[])").expect("array");
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE x TYPE bigint"), "0A000");
    assert_eq!(message(&e), "cannot alter type \"p\" because column \"t.c\" uses it");
    c.batch_execute("DROP TABLE t; CREATE DOMAIN dp AS p; CREATE TABLE t (c dp)").expect("domain");
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE x TYPE bigint"), "0A000");
    assert_eq!(message(&e), "cannot alter type \"p\" because column \"t.c\" uses it");
    c.batch_execute("DROP TABLE t; DROP DOMAIN dp; CREATE TYPE q AS (a p); CREATE TABLE t (c q)").expect("nested");
    let e = expect_code(c.simple_query("ALTER TYPE p ALTER ATTRIBUTE x TYPE bigint"), "0A000");
    assert_eq!(message(&e), "cannot alter type \"p\" because column \"t.c\" uses it");
    let e = expect_code(c.simple_query("ALTER TYPE q ALTER ATTRIBUTE a TYPE text"), "0A000");
    assert_eq!(message(&e), "cannot alter type \"q\" because column \"t.c\" uses it");
    // Once nothing stores the type, it changes.
    c.batch_execute("DROP TABLE t").expect("drop");
    c.batch_execute("ALTER TYPE p ALTER ATTRIBUTE x TYPE bigint").expect("unused");
    assert_eq!(attributes(&mut c, "p"), vec!["x|bigint|-", "z|integer|-"]);
}

#[test]
fn add_attribute_pads_stored_values_with_null() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int, z int); CREATE TYPE q AS (a p); CREATE DOMAIN dp AS p; \
         CREATE TABLE t (c p, arr p[], d dp, n q); \
         INSERT INTO t VALUES ((1, 2), ARRAY[(3, 4)::p], (5, 6), ROW((7, 8)::p))",
    )
    .expect("setup");
    c.batch_execute("ALTER TYPE p ADD ATTRIBUTE w text").expect("add");
    assert_eq!(rows(&mut c, "SELECT c, arr, d, n, (c).w IS NULL FROM t"), vec!["(1,2,)|{\"(3,4,)\"}|(5,6,)|(\"(7,8,)\")|t"]);
    c.batch_execute("INSERT INTO t (c) VALUES ((9, 9, 'w'))").expect("insert");
    assert_eq!(rows(&mut c, "SELECT (c).w FROM t ORDER BY (c).x"), vec!["NULL", "w"]);
}

#[test]
fn drop_attribute_of_a_type_a_table_uses() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int, z int); CREATE TABLE t (c p); INSERT INTO t VALUES ((1, 2)), (NULL)").expect("setup");
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE z").expect("drop");
    assert_eq!(rows(&mut c, "SELECT c FROM t ORDER BY (c).x"), vec!["(1)", "NULL"]);
    assert_eq!(attributes(&mut c, "p"), vec!["x|integer|-"]);
    // New values have the new shape; the old shape is refused.
    c.batch_execute("INSERT INTO t VALUES (ROW(3))").expect("insert");
    let e = expect_code(c.simple_query("INSERT INTO t VALUES (ROW(4, 5))"), "42846");
    assert_eq!(message(&e), "cannot cast type record to p");
    assert_eq!(detail(&e), "Input has too many columns.");
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x").expect("drop the last");
    assert_eq!(rows(&mut c, "SELECT c FROM t ORDER BY 1 NULLS LAST"), vec!["()", "()", "NULL"]);
    // Re-adding an attribute starts it out NULL in the stored values.
    c.batch_execute("ALTER TYPE p ADD ATTRIBUTE y text").expect("add");
    assert_eq!(rows(&mut c, "SELECT c FROM t ORDER BY 1 NULLS LAST"), vec!["()", "()", "NULL"]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM t WHERE (c).y IS NULL"), vec!["3"]);
}

#[test]
fn drop_attribute_rewrites_values_nested_in_arrays_domains_and_composites() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int, z int); CREATE TYPE q AS (a p, b int); CREATE DOMAIN dp AS p; \
         CREATE TABLE t (arr p[], d dp, n q, nn q[]); \
         INSERT INTO t VALUES (ARRAY[(1, 2)::p, (3, 4)::p], (5, 6), ROW((7, 8)::p, 9), ARRAY[ROW((10, 11)::p, 12)::q])",
    )
    .expect("setup");
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x").expect("drop");
    assert_eq!(rows(&mut c, "SELECT arr, d, n, nn FROM t"), vec![r#"{(2),(4)}|(6)|("(8)",9)|{"(\"(11)\",12)"}"#]);
    c.batch_execute("ALTER TYPE q DROP ATTRIBUTE b").expect("drop outer");
    assert_eq!(rows(&mut c, "SELECT n, nn FROM t"), vec![r#"("(8)")|{"(\"(11)\")"}"#]);
}

#[test]
fn drop_attribute_errors() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int)").expect("setup");
    let e = expect_code(c.simple_query("ALTER TYPE p DROP ATTRIBUTE nope"), "42703");
    assert_eq!(message(&e), "column \"nope\" of relation \"p\" does not exist");
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE IF EXISTS nope").expect("if exists");
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x").expect("drop");
    let e = expect_code(c.simple_query("ALTER TYPE p DROP ATTRIBUTE x, DROP ATTRIBUTE x"), "42703");
    assert_eq!(message(&e), "column \"x\" of relation \"p\" does not exist");
}

/// What the objects reading an attribute say when it is dropped without CASCADE.
fn dependents_of_drop(c: &mut Client, ty: &str, attr: &str) -> (String, String) {
    let e = expect_code(c.simple_query(&format!("ALTER TYPE {ty} DROP ATTRIBUTE {attr}")), "2BP01");
    assert_eq!(message(&e), format!("cannot drop column {attr} of composite type {ty} because other objects depend on it"));
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    (message(&e), detail(&e))
}

#[test]
fn drop_attribute_needs_cascade_for_expressions_reading_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int, z int); \
         CREATE TABLE t (c p, CHECK ((c).z > 0)); \
         INSERT INTO t VALUES ((1, 2))",
    )
    .expect("setup");
    assert_eq!(dependents_of_drop(&mut c, "p", "z").1, "constraint t_c_check on table t depends on column z of composite type p");
    // Other attributes are not read.
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x").expect("unrelated attribute");
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE z CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT conname FROM pg_constraint WHERE conrelid = 't'::regclass"), Vec::<String>::new());
    assert_eq!(rows(&mut c, "SELECT c FROM t"), vec!["()"]);

    c.batch_execute("CREATE TYPE p2 AS (x int, z int); CREATE TABLE t2 (c p2); CREATE VIEW v AS SELECT (c).z AS zz, (c).x AS xx FROM t2")
        .expect("view");
    assert_eq!(dependents_of_drop(&mut c, "p2", "z").1, "view v depends on column z of composite type p2");
    c.batch_execute("ALTER TYPE p2 DROP ATTRIBUTE z CASCADE").expect("cascade view");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname = 'v'"), vec!["0"]);

    c.batch_execute("CREATE TYPE p3 AS (x int, z int); CREATE TABLE t3 (c p3); CREATE INDEX t3i ON t3 (((c).z))").expect("index");
    assert_eq!(dependents_of_drop(&mut c, "p3", "z").1, "index t3i depends on column z of composite type p3");
    c.batch_execute("ALTER TYPE p3 DROP ATTRIBUTE z CASCADE").expect("cascade index");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname = 't3i'"), vec!["0"]);

    c.batch_execute("CREATE TYPE p4 AS (x int, z int); CREATE TABLE t4 (c p4, g int GENERATED ALWAYS AS ((c).z) STORED)")
        .expect("generated");
    assert_eq!(dependents_of_drop(&mut c, "p4", "z").1, "column g of table t4 depends on column z of composite type p4");
    c.batch_execute("ALTER TYPE p4 DROP ATTRIBUTE z CASCADE").expect("cascade generated");
    assert_eq!(
        rows(&mut c, "SELECT attname FROM pg_attribute WHERE attrelid = 't4'::regclass AND attnum > 0 AND NOT attisdropped"),
        vec!["c"]
    );

    c.batch_execute("CREATE TYPE p5 AS (x int, z int); CREATE DOMAIN d5 AS p5 CHECK ((VALUE).z > 0)").expect("domain");
    assert_eq!(dependents_of_drop(&mut c, "p5", "z").1, "constraint d5_check depends on column z of composite type p5");
    c.batch_execute("ALTER TYPE p5 DROP ATTRIBUTE z CASCADE").expect("cascade domain check");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_constraint WHERE contypid = 'd5'::regtype"), vec!["0"]);
}

#[test]
fn comments_on_composite_attributes() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int, z text)").expect("setup");
    c.batch_execute("COMMENT ON COLUMN p.x IS 'the x'").expect("comment");
    c.batch_execute("COMMENT ON COLUMN public.p.z IS 'the z'").expect("qualified");
    assert_eq!(rows(&mut c, "SELECT col_description('p'::regclass, 1), col_description('p'::regclass, 2)"), vec!["the x|the z"]);
    assert_eq!(rows(&mut c, "SELECT obj_description('p'::regclass, 'pg_class')"), vec!["NULL"]);
    assert_eq!(
        rows(
            &mut c,
            "SELECT objoid = 'p'::regclass, classoid::regclass, objsubid, description FROM pg_description \
             WHERE objoid = 'p'::regclass ORDER BY objsubid"
        ),
        vec!["t|pg_class|1|the x", "t|pg_class|2|the z"]
    );
    // The type's own comment is separate.
    c.batch_execute("COMMENT ON TYPE p IS 'the type'").expect("type comment");
    assert_eq!(
        rows(&mut c, "SELECT obj_description('p'::regtype, 'pg_type'), obj_description('p'::regclass, 'pg_class')"),
        vec!["the type|NULL"]
    );

    c.batch_execute("COMMENT ON COLUMN p.x IS NULL").expect("remove");
    assert_eq!(rows(&mut c, "SELECT col_description('p'::regclass, 1)"), vec!["NULL"]);
    // Renaming keeps the comment; dropping the attribute removes it.
    c.batch_execute("ALTER TYPE p RENAME ATTRIBUTE z TO zz").expect("rename");
    assert_eq!(rows(&mut c, "SELECT col_description('p'::regclass, 2)"), vec!["the z"]);
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE zz").expect("drop");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_description WHERE description = 'the z'"), vec!["0"]);
    // Dropping the type removes the comments with it.
    c.batch_execute("COMMENT ON COLUMN p.x IS 'again'; DROP TYPE p").expect("drop type");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_description WHERE description IN ('again', 'the type')"), vec!["0"]);

    c.batch_execute("CREATE TYPE p AS (x int); CREATE TYPE e AS ENUM ('a'); CREATE DOMAIN d AS int; CREATE TABLE t (a int)")
        .expect("types");
    let e = expect_code(c.simple_query("COMMENT ON COLUMN p.nope IS 'x'"), "42703");
    assert_eq!(message(&e), "column \"nope\" of relation \"p\" does not exist");
    let e = expect_code(c.simple_query("COMMENT ON COLUMN nosuch.x IS 'x'"), "42P01");
    assert_eq!(message(&e), "relation \"nosuch\" does not exist");
    for ty in ["e", "d"] {
        let e = expect_code(c.simple_query(&format!("COMMENT ON COLUMN {ty}.x IS 'x'")), "42P01");
        assert_eq!(message(&e), format!("relation \"{ty}\" does not exist"));
    }
    // A composite type's relation is none of the relation kinds COMMENT ON names.
    for (kind, what) in [("TABLE", "a table"), ("VIEW", "a view"), ("SEQUENCE", "a sequence"), ("INDEX", "an index")] {
        let e = expect_code(c.simple_query(&format!("COMMENT ON {kind} p IS 'x'")), "42809");
        assert_eq!(message(&e), format!("\"p\" is not {what}"));
    }
}

#[test]
fn composite_type_relation_resolves_as_regclass() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int); CREATE SCHEMA s; CREATE TYPE s.sp AS (y int); CREATE TYPE e AS ENUM ('a')").expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT 'p'::regclass::text, 'public.p'::regclass::text, to_regclass('p')::text, 's.sp'::regclass::text, to_regclass('e')::text"
        ),
        vec!["p|p|p|s.sp|NULL"]
    );
    assert_eq!(rows(&mut c, "SELECT 'p'::regclass::oid = typrelid FROM pg_type WHERE oid = 'p'::regtype"), vec!["t"]);
    assert_eq!(rows(&mut c, "SELECT relkind, pg_table_is_visible(oid) FROM pg_class WHERE oid = 'p'::regclass"), vec!["c|t"]);
    assert_eq!(rows(&mut c, "SELECT relname FROM pg_class WHERE oid = 'p'::regclass::oid::regclass::oid"), vec!["p"]);
    let e = expect_code(c.simple_query("SELECT 'e'::regclass"), "42P01");
    assert_eq!(message(&e), "relation \"e\" does not exist");
    let e = expect_code(c.simple_query("SELECT 'nosuch'::regclass"), "42P01");
    assert_eq!(message(&e), "relation \"nosuch\" does not exist");
}

#[test]
fn comments_on_domain_constraints() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE DOMAIN d AS int CONSTRAINT dc CHECK (VALUE > 0)").expect("setup");
    c.batch_execute("COMMENT ON CONSTRAINT dc ON DOMAIN d IS 'positive'").expect("comment");
    assert_eq!(
        rows(&mut c, "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'dc' AND contypid = 'd'::regtype"),
        vec!["positive"]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT classoid::regclass, objsubid, description FROM pg_description \
             WHERE objoid = (SELECT oid FROM pg_constraint WHERE conname = 'dc')"
        ),
        vec!["pg_constraint|0|positive"]
    );
    // The comment follows a rename and goes away with the constraint, or the domain.
    c.batch_execute("ALTER DOMAIN d RENAME CONSTRAINT dc TO dc2").expect("rename");
    assert_eq!(rows(&mut c, "SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'dc2'"), vec!["positive"]);
    c.batch_execute("ALTER DOMAIN d DROP CONSTRAINT dc2").expect("drop constraint");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_description WHERE description = 'positive'"), vec!["0"]);
    c.batch_execute("ALTER DOMAIN d ADD CONSTRAINT dc3 CHECK (VALUE < 100); COMMENT ON CONSTRAINT dc3 ON DOMAIN d IS 'small'")
        .expect("again");
    c.batch_execute("COMMENT ON CONSTRAINT dc3 ON DOMAIN d IS NULL").expect("remove");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_description WHERE description = 'small'"), vec!["0"]);
    c.batch_execute("COMMENT ON CONSTRAINT dc3 ON DOMAIN d IS 'small'; DROP DOMAIN d").expect("drop domain");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_description WHERE description = 'small'"), vec!["0"]);

    c.batch_execute("CREATE DOMAIN d AS int CONSTRAINT dc CHECK (VALUE > 0); CREATE TABLE t (a int CONSTRAINT tc CHECK (a > 0)); CREATE TYPE e AS ENUM ('a')")
        .expect("setup errors");
    let e = expect_code(c.simple_query("COMMENT ON CONSTRAINT nope ON DOMAIN d IS 'x'"), "42704");
    assert_eq!(message(&e), "constraint \"nope\" for domain d does not exist");
    let e = expect_code(c.simple_query("COMMENT ON CONSTRAINT tc ON DOMAIN d IS 'x'"), "42704");
    assert_eq!(message(&e), "constraint \"tc\" for domain d does not exist");
    let e = expect_code(c.simple_query("COMMENT ON CONSTRAINT dc ON DOMAIN nosuch IS 'x'"), "42704");
    assert_eq!(message(&e), "type \"nosuch\" does not exist");
    for ty in ["t", "e"] {
        let e = expect_code(c.simple_query(&format!("COMMENT ON CONSTRAINT dc ON DOMAIN {ty} IS 'x'")), "42809");
        assert_eq!(message(&e), format!("\"{ty}\" is not a domain"));
    }
    // Without DOMAIN the constraint is a table's.
    let e = expect_code(c.simple_query("COMMENT ON CONSTRAINT dc ON d IS 'x'"), "42P01");
    assert_eq!(message(&e), "relation \"d\" does not exist");
    let e = expect_code(c.simple_query("COMMENT ON CONSTRAINT dc ON t IS 'x'"), "42704");
    assert_eq!(message(&e), "constraint \"dc\" for table \"t\" does not exist");
}

#[test]
fn dependents_through_other_types_and_casts_are_listed() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int, y text); CREATE TYPE n AS (inner_p p, k int); CREATE DOMAIN dp AS p; \
         CREATE TABLE t (arr p[], dm dp, nn n, CONSTRAINT a CHECK ((arr[1]).x > 0), CONSTRAINT d CHECK ((dm).x > 1), \
           CONSTRAINT i CHECK (((nn).inner_p).x > 2)); \
         CREATE VIEW v AS SELECT (NULL::p).x; CREATE VIEW w AS SELECT x FROM v; CREATE VIEW whole AS SELECT NULL::p[] AS ps",
    )
    .expect("setup");
    let e = expect_code(c.simple_query("ALTER TYPE p DROP ATTRIBUTE x"), "2BP01");
    let on = "column x of composite type p";
    assert_eq!(
        detail(&e),
        format!(
            "constraint a on table t depends on {on}\nconstraint d on table t depends on {on}\nconstraint i on table t depends on {on}\n\
             view v depends on {on}\nview w depends on view v"
        )
    );
    let e = expect_code(c.simple_query("DROP TYPE p"), "2BP01");
    assert_eq!(
        detail(&e),
        "column arr of table t depends on type p[]\nview whole depends on type p[]\ncolumn inner_p of composite type n depends on type p\n\
         constraint i on table t depends on column inner_p of composite type n\ntype dp depends on type p\n\
         column dm of table t depends on type dp\nview v depends on type p\nview w depends on view v"
    );
    c.batch_execute("DROP TYPE p CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT attname FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 0 AND NOT attisdropped"), ["nn"]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname IN ('v', 'w', 'whole')"), ["0"]);
}

#[test]
fn a_type_change_names_its_typed_tables() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int); CREATE TABLE a OF p; CREATE TABLE b OF p; CREATE VIEW v AS SELECT x FROM a").expect("setup");
    let e = expect_code(c.simple_query("ALTER TYPE p ADD ATTRIBUTE y int"), "2BP01");
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("Use ALTER ... CASCADE to alter the typed tables too."));
    let e = expect_code(c.simple_query("DROP TYPE p"), "2BP01");
    assert_eq!(detail(&e), "table a depends on type p\nview v depends on table a\ntable b depends on type p");
    let e = expect_code(c.simple_query("CREATE TABLE c OF a"), "42809");
    assert_eq!(detail(&e), "A typed table must use a stand-alone composite type created with CREATE TYPE.");
    c.batch_execute("DROP TYPE p CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname IN ('a', 'b', 'v')"), ["0"]);
}

#[test]
fn a_composite_type_cannot_be_opened_as_a_relation() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE p AS (x int)").expect("setup");
    let e = expect_code(c.simple_query("SELECT * FROM p"), "42809");
    assert_eq!(message(&e), "cannot open relation \"p\"");
    assert_eq!(detail(&e), "This operation is not supported for composite types.");
    assert_eq!(e.as_db_error().and_then(|d| d.position().cloned()), Some(postgres::error::ErrorPosition::Original(15)));
    let e = expect_code(c.simple_query("ALTER TABLE p ADD COLUMN y int"), "42809");
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("Use ALTER TYPE instead."));
}

#[test]
fn a_table_partitioned_by_an_attribute_is_listed_without_its_parts() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int, y text); \
         CREATE TABLE part (c p, g int GENERATED ALWAYS AS ((c).x) STORED, CONSTRAINT own CHECK ((c).x > 0)); \
         CREATE TABLE t (c p, g int GENERATED ALWAYS AS ((c).x) STORED) PARTITION BY RANGE (((c).x)); \
         CREATE INDEX ti ON t (((c).x)); ALTER TABLE t ATTACH PARTITION part FOR VALUES FROM (0) TO (10); \
         CREATE TABLE u (c p, CONSTRAINT k CHECK ((c).x BETWEEN 1 AND 10))",
    )
    .expect("setup");
    let e = expect_code(c.simple_query("ALTER TYPE p DROP ATTRIBUTE x"), "2BP01");
    let on = "column x of composite type p";
    assert_eq!(detail(&e), format!("table t depends on {on}\nconstraint k on table u depends on {on}"));
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname IN ('t', 'part', 'ti')"), ["0"]);
}

#[test]
fn a_reader_of_an_attribute_and_of_a_table_partitioned_by_it_is_listed_once() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int, y text); CREATE TABLE pt (c p, k int) PARTITION BY RANGE (((c).x)); \
         CREATE VIEW pv AS SELECT (c).x FROM pt; CREATE VIEW pk AS SELECT k FROM pt; CREATE VIEW pvv AS SELECT x FROM pv; \
         CREATE MATERIALIZED VIEW pm AS SELECT (c).x FROM pt; CREATE TABLE o (a int); ALTER TABLE o ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY pol ON o USING (a IN (SELECT (c).x FROM pt))",
    )
    .expect("setup");
    let on = "column x of composite type p";
    assert_eq!(
        dependents_of_drop(&mut c, "p", "x").1,
        format!(
            "table pt depends on {on}\nview pk depends on table pt\nview pv depends on {on}\nview pvv depends on view pv\n\
             materialized view pm depends on {on}\npolicy pol on table o depends on {on}"
        )
    );
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT relname FROM pg_class WHERE relname IN ('pt', 'pv', 'pk', 'pvv', 'pm', 'o')"), ["o"]);
}

#[test]
fn dropping_a_collation_lists_what_reads_an_attribute_with_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE COLLATION c1 (locale = 'C', provider = 'libc'); CREATE TYPE p AS (x text COLLATE c1, y text); \
         CREATE TABLE t (c p, CONSTRAINT k CHECK ((c).x <> 'a'), CONSTRAINT keep CHECK ((c).y <> 'a')); \
         CREATE INDEX i ON t (((c).x)); CREATE VIEW v AS SELECT (c).x FROM t; CREATE VIEW w AS SELECT x FROM v; \
         CREATE TABLE g (c p, n int GENERATED ALWAYS AS (length((c).x)) STORED); CREATE TABLE typed OF p; \
         CREATE DOMAIN d AS p CONSTRAINT dk CHECK ((VALUE).x <> 'a')",
    )
    .expect("setup");
    let e = expect_code(c.simple_query("DROP COLLATION c1"), "2BP01");
    assert_eq!(
        detail(&e),
        "column x of composite type p depends on collation c1\nconstraint k on table t depends on collation c1\n\
         index i depends on collation c1\nview v depends on collation c1\nview w depends on view v\n\
         column n of table g depends on collation c1\ncolumn x of table typed depends on collation c1\n\
         constraint dk depends on collation c1"
    );
    c.batch_execute("DROP COLLATION c1 CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT conname FROM pg_constraint WHERE conname IN ('k', 'keep', 'dk')"), ["keep"]);
    assert_eq!(rows(&mut c, "SELECT relname FROM pg_class WHERE relname IN ('i', 'v', 'w', 'g', 't') ORDER BY 1"), ["g", "t"]);
}

#[test]
fn rules_reading_an_attribute_are_listed_and_dropped_with_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE p AS (x int, y int);
         CREATE TABLE t (id int, c p);
         CREATE TABLE lg (a int, c p);
         CREATE VIEW v AS SELECT (c).x AS x FROM t;
         CREATE RULE r1 AS ON INSERT TO t WHERE (new.c).x > 1 DO INSTEAD NOTHING;
         CREATE RULE r2 AS ON INSERT TO t DO ALSO UPDATE lg SET c.x = 1;
         CREATE RULE r3 AS ON DELETE TO t DO ALSO WITH q AS (DELETE FROM lg RETURNING (c).y) SELECT * FROM q WHERE q.y = (old.c).x;
         CREATE RULE r4 AS ON INSERT TO t DO ALSO SELECT (new.c).y;
         CREATE RULE r5 AS ON INSERT TO v DO INSTEAD SELECT (NULL::p).x;",
    )
    .expect("rules");
    let e = c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x").expect_err("rules read x");
    let on = "column x of composite type p";
    // The rule on the view goes with the view.
    assert_eq!(
        detail(&e),
        format!(
            "view v depends on {on}\nrule r1 on table t depends on {on}\nrule r2 on table t depends on {on}\nrule r3 on table t depends on {on}"
        )
    );
    c.batch_execute("ALTER TYPE p DROP ATTRIBUTE x CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT rulename FROM pg_rules WHERE tablename IN ('t', 'v') ORDER BY 1"), ["r4"]);
}

/// `(value).column` of a table's row type follows `ALTER TABLE ... RENAME COLUMN`, also where a view
/// was written with `(value).*`.
#[test]
fn reads_of_a_row_type_follow_a_renamed_column() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (i int, j text);
         CREATE TABLE tr (r t, i int CHECK (i <> (r).i));
         CREATE INDEX ix ON tr (((r).i));
         INSERT INTO tr VALUES (ROW(1, 'a'), 2);
         CREATE VIEW stars AS SELECT (r).* FROM tr;
         CREATE VIEW fields AS SELECT (r).i, i AS own FROM tr WHERE (r).i < tr.i;
         ALTER TABLE t RENAME COLUMN i TO w;",
    )
    .expect("rename");
    assert_eq!(rows(&mut c, "SELECT i || j FROM stars"), ["1a"]);
    assert_eq!(rows(&mut c, "SELECT i || ' ' || own FROM fields"), ["1 2"]);
    assert_eq!(rows(&mut c, "SELECT pg_get_viewdef('stars')"), [" SELECT (r).w AS i,\n    (r).j AS j\n   FROM tr;"]);
    assert_eq!(rows(&mut c, "SELECT pg_get_indexdef('ix'::regclass)"), ["CREATE INDEX ix ON public.tr USING btree (((r).w))"]);
    expect_code(c.batch_execute("INSERT INTO tr VALUES (ROW(3, 'a'), 3)"), "23514");
}

/// Rows from before `ADD COLUMN` read its default, which follows the type like stored values do.
#[test]
fn defaults_of_added_columns_follow_attributes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE c AS (a int, b int); CREATE TABLE r (a int, b int); CREATE TABLE t (i int); INSERT INTO t VALUES (1);
         ALTER TABLE t ADD x c DEFAULT ROW(1, 2)::c, ADD y c DEFAULT '(1,2)', ADD z c[] DEFAULT ARRAY[ROW(3, 4)::c],
           ADD w r DEFAULT ROW(5, 6)::r;
         ALTER TYPE c DROP ATTRIBUTE a; ALTER TABLE r DROP a;",
    )
    .expect("drop");
    assert_eq!(rows(&mut c, "SELECT (x).b, (y).b, (z[1]).b, (w).b FROM t"), ["2|2|4|6"]);
    c.batch_execute(
        "ALTER TABLE t ALTER x DROP DEFAULT, ALTER y DROP DEFAULT, ALTER z DROP DEFAULT, ALTER w DROP DEFAULT;
         ALTER TYPE c ADD ATTRIBUTE n int; INSERT INTO t (i, x) VALUES (2, (7, 8))",
    )
    .expect("add");
    assert_eq!(rows(&mut c, "SELECT x::text, y::text, z::text FROM t WHERE i = 1"), ["(2,)|(2,)|{\"(4,)\"}"]);
    assert_eq!(rows(&mut c, "SELECT (x).n FROM t ORDER BY i"), ["NULL", "8"]);
}
