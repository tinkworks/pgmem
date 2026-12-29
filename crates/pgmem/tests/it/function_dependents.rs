//! What a `DROP` that takes functions, or types they use, lists as depending on them (#404): the DETAIL of the error and the
//! notice of CASCADE. The conformance corpus (`ddl/function_dependents.slt`) has the codes and the results.

use crate::support::{RawConn, expect_code, setup};

/// Runs `setup_sql`, checks that `drop` fails with `lines` (object and what it depends on) and that with
/// CASCADE its notice lists the same objects.
fn assert_dependents(setup_sql: &str, drop: &str, lines: &[(&str, &str)]) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE FUNCTION f(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1'").expect("function");
    c.batch_execute(setup_sql).expect("setup");
    let e = expect_code(c.batch_execute(drop), "2BP01");
    let detail = e.as_db_error().and_then(|d| d.detail()).unwrap_or_default();
    let expected: Vec<String> = lines.iter().map(|(object, on)| format!("{object} depends on {on}")).collect();
    assert_eq!(detail.lines().collect::<Vec<_>>(), expected, "{drop}");
    let reply = RawConn::connect(&db, &mut c).query(&format!("{drop} CASCADE"));
    assert!(reply.errors.is_empty(), "{drop}: {:?}", reply.errors);
    let dropped: Vec<&str> = reply
        .notices
        .iter()
        .flat_map(|n| n.lines())
        .filter_map(|l| l.strip_prefix("drop cascades to "))
        .filter(|l| !l.ends_with("other objects"))
        .collect();
    assert_eq!(dropped, lines.iter().map(|(object, _)| *object).collect::<Vec<_>>(), "{drop}");
}

const F: &str = "function f(integer)";

#[test]
fn drop_function_lists_every_kind_of_user() {
    assert_dependents(
        "CREATE TABLE t (i int DEFAULT f(1), j int GENERATED ALWAYS AS (f(i)) STORED, CONSTRAINT c CHECK (f(i) > 0)); \
         CREATE INDEX ix ON t (i) WHERE f(i) > 1; CREATE STATISTICS st ON (f(i)), i FROM t; \
         CREATE VIEW v AS SELECT f(1) a; CREATE VIEW v2 AS SELECT a FROM v; CREATE MATERIALIZED VIEW mv AS SELECT f(1) a; \
         CREATE DOMAIN d AS int DEFAULT f(3); CREATE DOMAIN d2 AS int CONSTRAINT dc CHECK (f(VALUE) > 0); \
         CREATE TABLE p (i int) PARTITION BY LIST (f(i)); CREATE TABLE ex (i int, CONSTRAINT exc EXCLUDE USING btree (f(i) WITH =)); \
         CREATE FUNCTION h(a int DEFAULT f(1)) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
         CREATE FUNCTION atom() RETURNS int LANGUAGE sql RETURN f(1); CREATE VIEW va AS SELECT atom()",
        "DROP FUNCTION f(int)",
        &[
            ("default value for column i of table t", F),
            ("column j of table t", F),
            ("constraint c on table t", F),
            ("index ix", F),
            ("statistics object st", F),
            ("view v", F),
            ("view v2", "view v"),
            ("materialized view mv", F),
            ("type d", F),
            ("constraint dc", F),
            ("table p", F),
            ("constraint exc on table ex", F),
            ("function h(integer)", F),
            ("function atom()", F),
            ("view va", "function atom()"),
        ],
    );
}

#[test]
fn functions_dropped_together() {
    // What uses several is listed with the first.
    let two = "CREATE FUNCTION g(int) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE VIEW v AS SELECT f(1) a, g(1) b; CREATE VIEW w AS SELECT f(2)";
    assert_dependents(two, "DROP FUNCTION f(int), g(int)", &[("view v", F), ("view w", F)]);
    assert_dependents(two, "DROP FUNCTION g(int), f(int)", &[("view w", F), ("view v", "function g(integer)")]);
    // One of the functions uses the other.
    let nested = "CREATE FUNCTION g() RETURNS int LANGUAGE sql RETURN f(1); CREATE VIEW v AS SELECT g()";
    assert_dependents(nested, "DROP FUNCTION f(int), g()", &[("view v", "function g()")]);
    assert_dependents(nested, "DROP FUNCTION g(), f(int)", &[("view v", "function g()")]);
}

/// A partition's trigger is not listed: it goes with the one it was cloned from.
#[test]
fn triggers_on_partitions() {
    assert_dependents(
        "CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; \
         CREATE TABLE p (i int) PARTITION BY LIST (i); CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); \
         CREATE TRIGGER tr BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION trg(); \
         CREATE CONSTRAINT TRIGGER ctr AFTER INSERT ON p FOR EACH ROW EXECUTE FUNCTION trg()",
        "DROP FUNCTION trg()",
        &[("trigger tr on table p", "function trg()"), ("trigger ctr on table p", "function trg()")],
    );
}

#[test]
fn the_function_of_a_cast() {
    let on = "function to_c(integer)";
    assert_dependents(
        "CREATE TYPE c AS (x int); CREATE FUNCTION to_c(int) RETURNS c LANGUAGE sql IMMUTABLE AS 'SELECT ROW($1)::c'; \
         CREATE CAST (int AS c) WITH FUNCTION to_c(int); CREATE VIEW v AS SELECT 1::c AS c",
        "DROP FUNCTION to_c(int)",
        &[("cast from integer to c", on), ("view v", on)],
    );
}

#[test]
fn drop_schema_lists_users_outside() {
    let (sf, sg, s) = ("function s.f(integer)", "function s.g()", "schema s");
    assert_dependents(
        "CREATE SCHEMA s; CREATE FUNCTION s.f(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1'; \
         CREATE TABLE u (i int DEFAULT s.f(1), CONSTRAINT uc CHECK (s.f(i) > 0)); CREATE POLICY pol ON u USING (s.f(i) > 0); \
         CREATE VIEW v AS SELECT s.f(1); CREATE VIEW s.inside AS SELECT s.f(1); \
         CREATE FUNCTION s.g() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE VIEW w AS SELECT s.f(1), s.g()",
        "DROP SCHEMA s",
        &[
            (sf, s),
            ("default value for column i of table u", sf),
            ("constraint uc on table u", sf),
            ("policy pol on table u", sf),
            ("view v", sf),
            ("view s.inside", s),
            (sg, s),
            ("view w", sg),
        ],
    );
}

#[test]
fn drop_owned_lists_users_of_functions() {
    let (own, setup) = (
        "function own()",
        "DROP ROLE IF EXISTS fd_role; CREATE ROLE fd_role; \
         CREATE FUNCTION own() RETURNS int LANGUAGE sql AS 'SELECT 1'; ALTER FUNCTION own() OWNER TO fd_role; \
         CREATE TABLE ot (i int); ALTER TABLE ot OWNER TO fd_role; \
         CREATE VIEW v AS SELECT own() AS a, i FROM ot; CREATE TABLE u (i int DEFAULT own())",
    );
    assert_dependents(setup, "DROP OWNED BY fd_role", &[("default value for column i of table u", own), ("view v", "table ot")]);
}

/// What uses several objects of the role is listed once, with the newest of them.
#[test]
fn drop_owned_lists_an_object_once() {
    let role = "DROP ROLE IF EXISTS fd_role2; CREATE ROLE fd_role2";
    let function = "CREATE FUNCTION own() RETURNS int LANGUAGE sql AS 'SELECT 1'; ALTER FUNCTION own() OWNER TO fd_role2";
    let ty = "CREATE TYPE kind AS ENUM ('a'); ALTER TYPE kind OWNER TO fd_role2";
    let collation = "CREATE COLLATION coll FROM \"C\"; ALTER COLLATION coll OWNER TO fd_role2";
    let with_type = "CREATE VIEW w AS SELECT own(), 'a'::kind; CREATE VIEW x AS SELECT 'a'::kind";
    let with_collation = "CREATE VIEW w AS SELECT own(), 'a' COLLATE coll AS c";
    let (own, drop) = ("function own()", "DROP OWNED BY fd_role2");
    for (setup, lines) in [
        ([function, ty, with_type], &[("view w", "type kind"), ("view x", "type kind")][..]),
        ([ty, function, with_type], &[("view x", "type kind"), ("view w", own)]),
        ([function, collation, with_collation], &[("view w", "collation coll")]),
        ([collation, function, with_collation], &[("view w", own)]),
    ] {
        assert_dependents(&format!("{role}; {}", setup.join("; ")), drop, lines);
    }
}

/// Functions marked `DEPENDS ON EXTENSION` go with it, and what uses them needs CASCADE.
#[test]
fn drop_extension_lists_users_of_marked_functions() {
    let (to_c, f) = ("function to_c(integer)", "function f(integer)");
    assert_dependents(
        "CREATE EXTENSION hstore; ALTER FUNCTION f(int) DEPENDS ON EXTENSION hstore; \
         CREATE TYPE c AS (x int); CREATE FUNCTION to_c(int) RETURNS c LANGUAGE sql IMMUTABLE AS 'SELECT ROW($1)::c'; \
         CREATE CAST (int AS c) WITH FUNCTION to_c(int) AS ASSIGNMENT; ALTER FUNCTION to_c(int) DEPENDS ON EXTENSION hstore; \
         CREATE TABLE t (i int DEFAULT f(1), d c DEFAULT 1); CREATE VIEW v AS SELECT 1::c AS c; \
         CREATE MATERIALIZED VIEW mv AS SELECT f(1) AS x",
        "DROP EXTENSION hstore",
        &[
            ("default value for column i of table t", f),
            ("materialized view mv", f),
            ("cast from integer to c", to_c),
            ("default value for column d of table t", to_c),
            ("view v", to_c),
        ],
    );
}

/// The functions over a type or row type go with it, and so does what uses them.
#[test]
fn drop_type_lists_the_functions_over_it() {
    const G: &str = "function g(en)";
    let setup = |more: &str| {
        format!(
            "CREATE TYPE en AS ENUM ('a'); CREATE FUNCTION g(en) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1'; CREATE TABLE t (e en, i int); {more}"
        )
    };
    assert_dependents(
        &setup(
            "CREATE VIEW v AS SELECT g(e) AS x FROM t; CREATE INDEX ix ON t (g(e)); CREATE FUNCTION h(en[]) RETURNS en LANGUAGE sql AS 'SELECT NULL::en'",
        ),
        "DROP TYPE en",
        &[(G, "type en"), ("column e of table t", "type en"), ("view v", "column e of table t"), ("function h(en[])", "type en")],
    );
    // A view that calls a function newer than the table goes with the function.
    assert_dependents(
        &setup("CREATE FUNCTION h(en) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE VIEW v AS SELECT h(e) AS x FROM t"),
        "DROP TYPE en",
        &[(G, "type en"), ("column e of table t", "type en"), ("function h(en)", "type en"), ("view v", "function h(en)")],
    );
    // One that uses both goes with the first.
    assert_dependents(
        &setup(
            "CREATE DOMAIN d AS int; CREATE FUNCTION h(en, d) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE FUNCTION k(d) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        ),
        "DROP TYPE en, d",
        &[("function k(d)", "type d"), (G, "type en"), ("column e of table t", "type en"), ("function h(en,d)", "type en")],
    );
}

#[test]
fn drop_table_lists_the_functions_over_its_row_type() {
    // A function can have the name of the table.
    assert_dependents(
        "CREATE TABLE t (i int); CREATE FUNCTION t(t) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE VIEW v AS SELECT i FROM t; \
         CREATE FUNCTION g(v) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE TABLE child () INHERITS (t); \
         CREATE FUNCTION h(child) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "DROP TABLE t",
        &[
            ("function t(t)", "type t"),
            ("view v", "table t"),
            ("function g(v)", "type v"),
            ("table child", "table t"),
            ("function h(child)", "type child"),
        ],
    );
    // What uses the row type of a partition too is listed with the partition.
    assert_dependents(
        "CREATE TABLE p (i int) PARTITION BY LIST (i); CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); CREATE TABLE u (a p, b p1); \
         CREATE FUNCTION g(p1, p) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE FUNCTION h(p) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "DROP TABLE p",
        &[
            ("column a of table u", "type p"),
            ("function h(p)", "type p"),
            ("column b of table u", "type p1"),
            ("function g(p1,p)", "type p1"),
        ],
    );
}

#[test]
fn drop_schema_lists_a_function_over_several_of_its_types_once() {
    assert_dependents(
        "CREATE SCHEMA s; CREATE TYPE s.a AS ENUM ('x'); CREATE TABLE s.b (i int); \
         CREATE FUNCTION g(s.a, s.b) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE FUNCTION s.h(s.a) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "DROP SCHEMA s",
        &[("type s.a", "schema s"), ("table s.b", "schema s"), ("function g(s.a,s.b)", "type s.b"), ("function s.h(s.a)", "schema s")],
    );
}

/// The constructors go with a range type, and what uses them is listed with them, unless something else
/// that depends on the type takes it along.
#[test]
fn drop_type_lists_the_users_of_its_constructors() {
    const TWO: &str = "function rng(integer,integer)";
    const TYPE: &str = "type rng";
    assert_dependents(
        "CREATE TYPE rng AS RANGE (subtype = int); CREATE TABLE a (c rng[]); CREATE TABLE m (c rng_multirange[]); \
         CREATE VIEW m0 AS SELECT isempty(rng_multirange()) e; CREATE TABLE mu (c rng_multirange); \
         CREATE VIEW m1 AS SELECT isempty(rng_multirange(rng(1, 2))) e; CREATE VIEW r3 AS SELECT lower(rng(1, 2, '[]')); \
         CREATE TABLE t (i int DEFAULT lower(rng(1, 2)), j int GENERATED ALWAYS AS (upper(rng(i, 9))) STORED, \
             CONSTRAINT c CHECK (NOT isempty(rng(i, 9)))); \
         CREATE INDEX ix ON t (lower(rng(i, 9))); CREATE STATISTICS st ON (lower(rng(i, 9))), i FROM t; \
         CREATE POLICY p ON t USING (isempty(rng(i, 9))); CREATE DOMAIN d AS int CONSTRAINT dc CHECK (NOT isempty(rng(VALUE, 9))); \
         CREATE FUNCTION g() RETURNS int LANGUAGE sql RETURN lower(rng(1, 2)); CREATE VIEW vg AS SELECT g()",
        "DROP TYPE rng",
        &[
            ("column c of table a", "type rng[]"),
            ("default value for column i of table t", TWO),
            ("column j of table t", TWO),
            ("constraint c on table t", TWO),
            ("index ix", TWO),
            ("statistics object st", TWO),
            ("policy p on table t", TWO),
            ("constraint dc", TWO),
            ("function g()", TWO),
            ("view vg", "function g()"),
            ("view r3", "function rng(integer,integer,text)"),
            ("column c of table m", "type rng_multirange[]"),
            ("view m0", "function rng_multirange()"),
            ("view m1", "function rng_multirange(rng)"),
            ("column c of table mu", "type rng_multirange"),
        ],
    );
    assert_dependents(
        "CREATE TYPE rng AS RANGE (subtype = int); CREATE TABLE t (r rng DEFAULT rng(1, 2) CHECK (r <> rng(3, 4)), i int); \
         CREATE POLICY p ON t USING (r <> rng(i, 9)); CREATE FUNCTION g(rng) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1'; \
         CREATE VIEW v AS SELECT g(rng(1, 2))",
        "DROP TYPE rng",
        &[
            ("column r of table t", TYPE),
            ("policy p on table t", "column r of table t"),
            ("function g(rng)", TYPE),
            ("view v", "function g(rng)"),
        ],
    );
}

#[test]
fn drop_function_lists_what_uses_it_without_a_call() {
    assert_dependents(
        "CREATE TYPE comp AS (x int); CREATE FUNCTION conv(int) RETURNS comp IMMUTABLE LANGUAGE sql AS 'SELECT ROW($1)::comp'; \
         CREATE CAST (int AS comp) WITH FUNCTION conv(int); CREATE TABLE t (i int, p regproc DEFAULT 'conv'); \
         CREATE POLICY p1 ON t USING ((i::comp).x > 0); CREATE POLICY p2 ON t USING (p = 'conv'::regproc); \
         CREATE RULE r1 AS ON INSERT TO t DO ALSO DELETE FROM t WHERE i = (NEW.i::comp).x; \
         CREATE DOMAIN d AS regproc CONSTRAINT dc CHECK (VALUE <> 'conv'::regproc); \
         CREATE FUNCTION g(p regproc DEFAULT 'conv') RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "DROP FUNCTION conv(int)",
        &[
            ("cast from integer to comp", "function conv(integer)"),
            ("default value for column p of table t", "function conv(integer)"),
            ("policy p1 on table t", "function conv(integer)"),
            ("policy p2 on table t", "function conv(integer)"),
            ("rule r1 on table t", "function conv(integer)"),
            ("constraint dc", "function conv(integer)"),
            ("function g(regproc)", "function conv(integer)"),
        ],
    );
}

#[test]
fn drop_type_lists_regtype_constants() {
    const TYPE: &str = "type rng";
    assert_dependents(
        "CREATE TYPE rng AS RANGE (subtype = int); \
         CREATE TABLE t (m regtype DEFAULT 'rng_multirange', a regtype DEFAULT 'rng[]', r regtype DEFAULT 'rng', n regtype DEFAULT 'rng_multirange[]', \
         s text DEFAULT 'rng', l regtype[] DEFAULT '{rng}', g bool GENERATED ALWAYS AS (r = 'rng'::regtype) STORED, CONSTRAINT c CHECK (r <> 'rng'::regtype)); \
         CREATE INDEX i ON t (r) WHERE r = 'rng'::regtype; CREATE POLICY p ON t USING (r = 'rng'::regtype); \
         CREATE STATISTICS st ON (r = 'rng'::regtype), s FROM t; CREATE DOMAIN d AS regtype DEFAULT 'rng'; \
         CREATE FUNCTION f(r regtype DEFAULT 'rng') RETURNS regtype LANGUAGE sql RETURN r; \
         CREATE FUNCTION g() RETURNS regtype LANGUAGE sql RETURN 'rng'::regtype; CREATE VIEW v AS SELECT g() AS g; \
         CREATE VIEW w AS SELECT 'rng[]'::regtype AS t; CREATE TABLE pt (r regtype) PARTITION BY LIST ((r = 'rng'::regtype))",
        "DROP TYPE rng",
        &[
            ("default value for column a of table t", "type rng[]"),
            ("view w", "type rng[]"),
            ("default value for column n of table t", "type rng_multirange[]"),
            ("default value for column m of table t", "type rng_multirange"),
            ("default value for column r of table t", TYPE),
            ("column g of table t", TYPE),
            ("constraint c on table t", TYPE),
            ("index i", TYPE),
            ("policy p on table t", TYPE),
            ("statistics object st", TYPE),
            ("type d", TYPE),
            ("function f(regtype)", TYPE),
            ("function g()", TYPE),
            ("view v", "function g()"),
            ("table pt", TYPE),
        ],
    );
    assert_dependents(
        "CREATE TABLE rel (i int); CREATE TABLE t (r regtype DEFAULT 'rel', a regtype DEFAULT 'rel[]')",
        "DROP TABLE rel",
        &[("default value for column a of table t", "type rel[]"), ("default value for column r of table t", "type rel")],
    );
}

#[test]
fn drop_schema_and_collation_list_constants() {
    const SCHEMA: &str = "schema s";
    assert_dependents(
        "CREATE SCHEMA s; CREATE TABLE t (n regnamespace DEFAULT 's', l regnamespace[] DEFAULT '{s}', x text DEFAULT 's', \
         g bool GENERATED ALWAYS AS (n = 's'::regnamespace) STORED, CONSTRAINT c CHECK (n <> 's'::regnamespace)); \
         CREATE COLLATION s.co FROM \"C\"; CREATE TABLE u (c regcollation DEFAULT 's.co', n regnamespace DEFAULT 's'); \
         CREATE POLICY p ON t USING (n = 's'::regnamespace); CREATE DOMAIN d AS regnamespace DEFAULT 's'; CREATE TABLE ud (x d); \
         CREATE FUNCTION g() RETURNS regnamespace LANGUAGE sql RETURN 's'::regnamespace; CREATE VIEW v AS SELECT g() AS g; \
         CREATE VIEW w AS SELECT 's'::regnamespace AS n; CREATE VIEW w2 AS SELECT n FROM w; \
         CREATE TABLE s.own (n regnamespace DEFAULT 's'); CREATE TABLE pt (n regnamespace) PARTITION BY LIST ((n = 's'::regnamespace))",
        "DROP SCHEMA s",
        &[
            ("default value for column n of table t", SCHEMA),
            ("column g of table t", SCHEMA),
            ("constraint c on table t", SCHEMA),
            ("collation s.co", SCHEMA),
            ("default value for column c of table u", "collation s.co"),
            ("default value for column n of table u", SCHEMA),
            ("policy p on table t", SCHEMA),
            ("type d", SCHEMA),
            ("column x of table ud", "type d"),
            ("function g()", SCHEMA),
            ("view v", "function g()"),
            ("view w", SCHEMA),
            ("view w2", "view w"),
            ("table s.own", SCHEMA),
            ("table pt", SCHEMA),
        ],
    );
    assert_dependents(
        "CREATE COLLATION co FROM \"C\"; CREATE TABLE t (c regcollation DEFAULT 'co', x text COLLATE co); \
         CREATE VIEW v AS SELECT 'co'::regcollation AS c",
        "DROP COLLATION co",
        &[("column x of table t", "collation co"), ("default value for column c of table t", "collation co"), ("view v", "collation co")],
    );
}

/// Each is found from the other, and the search ends (it did not).
#[test]
fn drop_of_types_and_functions_that_use_each_other_ends() {
    const FUNCTION: &str = "CREATE OR REPLACE FUNCTION d(int, int) RETURNS float8 IMMUTABLE LANGUAGE sql RETURN";
    let diff = format!(
        "{FUNCTION} 1; CREATE TYPE rng AS RANGE (subtype = int, subtype_diff = d); \
         CREATE FUNCTION g(int) RETURNS int IMMUTABLE LANGUAGE sql RETURN upper(rng(1, $1)); {FUNCTION} g($1); \
         CREATE VIEW v AS SELECT g(1) AS a, d(1, 2) AS b"
    );
    assert_dependents(
        &diff,
        "DROP TYPE rng",
        &[
            ("function g(integer)", "function rng(integer,integer)"),
            ("function d(integer,integer)", "function g(integer)"),
            ("view v", "function g(integer)"),
        ],
    );
    let domain = "CREATE DOMAIN dom AS int; CREATE TYPE rng AS RANGE (subtype = dom); ALTER DOMAIN dom SET DEFAULT lower(rng(1, 2))::int";
    assert_dependents(domain, "DROP TYPE rng", &[("type dom", "function rng(dom,dom)")]);
    assert_dependents(domain, "DROP DOMAIN dom", &[("type rng", "type dom")]);
}

#[test]
fn drop_table_lists_bodies_and_materialized_views() {
    assert_dependents(
        "CREATE TABLE t (a int PRIMARY KEY, b text); CREATE VIEW v1 AS SELECT a FROM t; \
         CREATE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM t); \
         CREATE MATERIALIZED VIEW m AS SELECT b FROM t; CREATE VIEW v2 AS SELECT b, f() FROM m; CREATE TABLE c () INHERITS (t); \
         CREATE TABLE k (r int REFERENCES t, z t); CREATE FUNCTION g() RETURNS int LANGUAGE sql RETURN (SELECT max(r) FROM k); \
         CREATE FUNCTION h() RETURNS int LANGUAGE sql RETURN (SELECT max(a) FROM c)",
        "DROP TABLE t",
        &[
            ("column z of table k", "type t"),
            ("view v1", "table t"),
            ("function f()", "table t"),
            ("materialized view m", "table t"),
            ("view v2", "materialized view m"),
            ("table c", "table t"),
            ("function h()", "table c"),
            ("constraint k_r_fkey on table k", "table t"),
        ],
    );
}

#[test]
fn drop_column_lists_bodies_and_what_calls_them() {
    assert_dependents(
        "CREATE TABLE t (a int); CREATE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN (SELECT count(a) FROM t); \
         CREATE FUNCTION g() RETURNS bigint LANGUAGE sql RETURN f(); CREATE VIEW w AS SELECT g() x; \
         CREATE TABLE u (i bigint DEFAULT f(), CONSTRAINT uc CHECK (f() > 0)); CREATE POLICY p ON u USING (f() > 0)",
        "ALTER TABLE t DROP COLUMN a",
        &[
            ("function f()", "column a of table t"),
            ("function g()", "function f()"),
            ("view w", "function g()"),
            ("default value for column i of table u", "function f()"),
            ("constraint uc on table u", "function f()"),
            ("policy p on table u", "function f()"),
        ],
    );
}

#[test]
fn tables_dropped_together_list_each_dependent_once() {
    assert_dependents(
        "CREATE TABLE t (a int PRIMARY KEY); CREATE TABLE u (r int REFERENCES t, z int); CREATE VIEW v AS SELECT a, z FROM t, u; \
         CREATE MATERIALIZED VIEW m AS SELECT z FROM u; CREATE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM t)",
        "DROP TABLE u, t",
        &[("function f()", "table t"), ("view v", "table u"), ("materialized view m", "table u")],
    );
}

#[test]
fn drop_schema_lists_the_users_of_its_relations() {
    assert_dependents(
        "CREATE SCHEMA s; CREATE TABLE s.t (a int); CREATE FUNCTION f() RETURNS int LANGUAGE sql RETURN (SELECT max(a) FROM s.t); \
         CREATE VIEW s.v AS SELECT a FROM s.t; CREATE MATERIALIZED VIEW m AS SELECT a, f() FROM s.v",
        "DROP SCHEMA s",
        &[("table s.t", "schema s"), ("function f()", "table s.t"), ("view s.v", "schema s"), ("materialized view m", "view s.v")],
    );
}

#[test]
fn a_foreign_key_keeps_the_partitions_it_references() {
    assert_dependents(
        "CREATE TABLE a (i int PRIMARY KEY) PARTITION BY LIST (i); CREATE TABLE a1 PARTITION OF a FOR VALUES IN (1); \
         CREATE TABLE c (i int REFERENCES a); CREATE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM a1)",
        "DROP TABLE a1",
        &[("constraint c_i_fkey on table c", "table a1"), ("function f()", "table a1")],
    );
}

#[test]
fn drop_type_lists_what_reads_its_columns() {
    let setup = "CREATE TYPE ty AS ENUM ('a'); CREATE TABLE t (a int, m ty); CREATE VIEW v AS SELECT m FROM t; \
         CREATE FUNCTION b() RETURNS bigint LANGUAGE sql RETURN (SELECT count(m) FROM t); \
         CREATE MATERIALIZED VIEW mv AS SELECT b() AS n; CREATE FUNCTION arg(ty) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
         CREATE FUNCTION calls() RETURNS int LANGUAGE sql RETURN arg('a'); CREATE TABLE u (n bigint DEFAULT b(), x ty[])";
    let users = [
        ("column x of table u", "type ty[]"),
        ("column m of table t", "type ty"),
        ("view v", "column m of table t"),
        ("function b()", "column m of table t"),
        ("materialized view mv", "function b()"),
        ("default value for column n of table u", "function b()"),
        ("function arg(ty)", "type ty"),
        ("function calls()", "type ty"),
    ];
    assert_dependents(setup, "DROP TYPE ty", &users);
}

#[test]
fn types_dropped_together_list_each_dependent_once() {
    assert_dependents(
        "CREATE TYPE a AS ENUM ('x'); CREATE TYPE b AS (i int, x a); CREATE TABLE t (p a, q b); \
         CREATE FUNCTION g(a, b) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
         CREATE FUNCTION h() RETURNS bigint LANGUAGE sql RETURN (SELECT count(p) + count(q) FROM t)",
        "DROP TYPE a, b",
        &[
            ("column q of table t", "type b"),
            ("column p of table t", "type a"),
            ("function h()", "column p of table t"),
            ("function g(a,b)", "type a"),
        ],
    );
}

#[test]
fn drop_attribute_lists_bodies_and_domains() {
    assert_dependents(
        "CREATE TYPE c AS (k int, m text); CREATE TABLE t (a int, r c); CREATE VIEW v AS SELECT (r).m FROM t; \
         CREATE FUNCTION b() RETURNS bigint LANGUAGE sql RETURN (SELECT count((r).m) FROM t); CREATE VIEW w AS SELECT b() AS n; \
         CREATE FUNCTION arg(x text DEFAULT ((1, 'q')::c).m) RETURNS int LANGUAGE sql AS 'SELECT 1'; \
         CREATE FUNCTION other() RETURNS bigint LANGUAGE sql RETURN (SELECT count((r).k) FROM t); \
         CREATE DOMAIN d AS text DEFAULT ((1, 'q')::c).m; CREATE TABLE u (i d, r c, CONSTRAINT uc CHECK ((r).m <> 'z'))",
        "ALTER TYPE c DROP ATTRIBUTE m",
        &[
            ("view v", "column m of composite type c"),
            ("function b()", "column m of composite type c"),
            ("view w", "function b()"),
            ("function arg(text)", "column m of composite type c"),
            ("type d", "column m of composite type c"),
            ("column i of table u", "type d"),
            ("constraint uc on table u", "column m of composite type c"),
        ],
    );
}

/// A type that only a column definition list, or a column of `JSON_TABLE`, names.
#[test]
fn drop_type_lists_column_definition_lists() {
    assert_dependents(
        "CREATE TYPE ty AS ENUM ('a'); CREATE TABLE r (a int); \
         CREATE VIEW v AS SELECT count(*) AS n FROM json_to_recordset('[]') AS x(a int, b ty); CREATE VIEW w AS SELECT n FROM v; \
         CREATE VIEW va AS SELECT count(*) AS n FROM json_to_recordset('[]') AS x(b ty[]); \
         CREATE VIEW vj AS SELECT count(*) AS n FROM JSON_TABLE(jsonb '[]', '$[*]' COLUMNS (a int, b ty PATH '$')); \
         CREATE MATERIALIZED VIEW mv AS SELECT count(*) AS n FROM json_to_recordset('[]') AS x(b ty); \
         CREATE FUNCTION b() RETURNS bigint LANGUAGE sql RETURN (SELECT count(b) FROM json_to_recordset('[]') AS x(b ty)); \
         CREATE POLICY po ON r USING (a = (SELECT count(*) FROM json_to_recordset('[]') AS x(b ty)))",
        "DROP TYPE ty",
        &[
            ("view va", "type ty[]"),
            ("view v", "type ty"),
            ("view w", "view v"),
            ("view vj", "type ty"),
            ("materialized view mv", "type ty"),
            ("function b()", "type ty"),
            ("policy po on table r", "type ty"),
        ],
    );
}

/// `DROP SCHEMA` follows `pg_depend` from all the schemas together: an object in one of them can be listed with what
/// it uses in another.
#[test]
fn schemas_dropped_together() {
    let both = "CREATE SCHEMA a; CREATE SCHEMA b; CREATE TABLE a.t (i int); CREATE TYPE a.c AS (p int, q text); CREATE TABLE b.u (i int); \
        CREATE VIEW b.v AS SELECT i FROM a.t; CREATE VIEW w AS SELECT i FROM b.v; CREATE TABLE holds (c a.c, i int); \
        CREATE FUNCTION g() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT (c).p FROM holds; END; CREATE VIEW x AS SELECT g()";
    let (t, c) = ("table a.t", "type a.c");
    let column = "column c of table holds";
    assert_dependents(
        both,
        "DROP SCHEMA a",
        &[
            (t, "schema a"),
            ("view b.v", t),
            ("view w", "view b.v"),
            (c, "schema a"),
            (column, c),
            ("function g()", column),
            ("view x", "function g()"),
        ],
    );
    for drop in ["DROP SCHEMA a, b", "DROP SCHEMA IF EXISTS a, nope, b"] {
        assert_dependents(
            both,
            drop,
            &[
                ("table b.u", "schema b"),
                (t, "schema a"),
                ("view b.v", t),
                ("view w", "view b.v"),
                (c, "schema a"),
                (column, c),
                ("function g()", column),
                ("view x", "function g()"),
            ],
        );
    }
    assert_dependents(
        both,
        "DROP SCHEMA b, a",
        &[
            (t, "schema a"),
            (c, "schema a"),
            (column, c),
            ("function g()", column),
            ("view x", "function g()"),
            ("table b.u", "schema b"),
            ("view b.v", "schema b"),
            ("view w", "view b.v"),
        ],
    );
}

/// What pgmem provides for an extension is as old as the extension, and its members don't show.
#[test]
fn a_schema_with_an_extension() {
    assert_dependents(
        "CREATE SCHEMA a; CREATE EXTENSION hstore SCHEMA a; CREATE TABLE a.m (i int); ALTER EXTENSION hstore ADD TABLE a.m; \
         CREATE VIEW v AS SELECT i FROM a.m; CREATE TABLE h (h a.hstore, i int); CREATE TABLE a.k (h a.hstore)",
        "DROP SCHEMA a",
        &[("extension hstore", "schema a"), ("column h of table h", "type a.hstore"), ("view v", "table a.m"), ("table a.k", "schema a")],
    );
}

/// `DROP OWNED` starts from everything the role owns, the newest first.
#[test]
fn drop_owned_lists_users_of_every_kind() {
    let setup_sql = "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'it_owner_404') THEN DROP OWNED BY it_owner_404; \
         DROP ROLE it_owner_404; END IF; END $$; CREATE ROLE it_owner_404; \
         CREATE SCHEMA a; CREATE TABLE a.t (i int); ALTER SCHEMA a OWNER TO it_owner_404; \
         CREATE TYPE c AS (p int, q text); ALTER TYPE c OWNER TO it_owner_404; ALTER FUNCTION f(int) OWNER TO it_owner_404; \
         CREATE TABLE holds (c c, i int DEFAULT f(1)); CREATE VIEW v AS SELECT i FROM a.t; \
         CREATE FUNCTION g() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT (c).p FROM holds; END";
    assert_dependents(
        setup_sql,
        "DROP OWNED BY it_owner_404",
        &[
            ("default value for column i of table holds", F),
            ("table a.t", "schema a"),
            ("view v", "table a.t"),
            ("column c of table holds", "type c"),
            ("function g()", "column c of table holds"),
        ],
    );
}

/// The client gets 100 lines (`MAX_REPORTED_DEPS`).
#[test]
fn long_lists_are_cut() {
    for (count, more) in [
        (100, None),
        (101, Some("and 1 other object (see server log for list)")),
        (103, Some("and 3 other objects (see server log for list)")),
    ] {
        let (db, mut c) = setup();
        let tables: String = (0..count).map(|i| format!("CREATE TABLE a.t{i} (i int); ")).collect();
        c.batch_execute(&format!("CREATE SCHEMA a; {tables}")).expect("setup");
        let e = expect_code(c.batch_execute("DROP SCHEMA a"), "2BP01");
        let detail = e.as_db_error().and_then(|d| d.detail()).unwrap_or_default();
        assert_eq!(detail.lines().count(), 100 + usize::from(more.is_some()));
        assert_eq!(detail.lines().nth(100), more);
        let reply = RawConn::connect(&db, &mut c).query("DROP SCHEMA a CASCADE");
        let lines: Vec<&str> = reply.notices.iter().flat_map(|n| n.lines()).collect();
        assert!(lines.contains(&format!("drop cascades to {count} other objects").as_str()), "{lines:?}");
        assert_eq!(lines.iter().copied().find(|l| l.starts_with("and ")), more);
    }
}

/// So are those that other drops list.
#[test]
fn long_lists_of_other_drops_are_cut() {
    let tables = |column: &str| -> String { (0..102).map(|i| format!("CREATE TABLE t{i} (i int, {column}); ")).collect() };
    for (setup_sql, drop) in [
        (format!("CREATE COLLATION co FROM \"C\"; {}", tables("x text COLLATE co")), "DROP COLLATION co"),
        (format!("CREATE EXTENSION citext; {}", tables("x citext")), "DROP EXTENSION citext"),
        (format!("CREATE TABLE k (i int CONSTRAINT kp PRIMARY KEY); {}", tables("x int REFERENCES k")), "ALTER TABLE k DROP CONSTRAINT kp"),
    ] {
        let (_db, mut c) = setup();
        c.batch_execute(&setup_sql).expect("setup");
        let e = expect_code(c.batch_execute(drop), "2BP01");
        let detail = e.as_db_error().and_then(|d| d.detail()).unwrap_or_default();
        assert_eq!(detail.lines().count(), 101, "{drop}");
        assert_eq!(detail.lines().last(), Some("and 2 other objects (see server log for list)"), "{drop}");
    }
}
