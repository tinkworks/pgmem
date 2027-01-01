//! CREATE / DROP EXTENSION and the functions and types of pgcrypto, uuid-ossp, citext,
//! pg_trgm and hstore.

use crate::support::{expect_code, message, setup, texts};

fn rows(c: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

fn install(c: &mut postgres::Client) {
    c.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS pgcrypto; CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\"; CREATE EXTENSION IF NOT EXISTS citext;
         CREATE EXTENSION IF NOT EXISTS pg_trgm; CREATE EXTENSION IF NOT EXISTS hstore",
    )
    .expect("extensions");
}

#[test]
fn extension_ddl_and_catalog() {
    let (_db, mut c) = setup();
    install(&mut c);
    let e = expect_code(c.batch_execute("CREATE EXTENSION pgcrypto"), "42710");
    assert_eq!(message(&e), "extension \"pgcrypto\" already exists");
    let e = expect_code(c.batch_execute("CREATE EXTENSION no_such_extension"), "0A000");
    assert_eq!(message(&e), "extension \"no_such_extension\" is not available");
    assert_eq!(
        rows(
            &mut c,
            "SELECT extname FROM pg_extension WHERE extname IN ('citext', 'hstore', 'pg_trgm', 'pgcrypto', 'uuid-ossp') ORDER BY 1"
        ),
        [["citext"], ["hstore"], ["pg_trgm"], ["pgcrypto"], ["uuid-ossp"]]
    );
    c.batch_execute("CREATE TABLE members (email citext PRIMARY KEY)").expect("citext column");
    let e = expect_code(c.batch_execute("DROP EXTENSION citext"), "2BP01");
    assert_eq!(message(&e), "cannot drop extension citext because other objects depend on it");
    c.batch_execute("DROP EXTENSION hstore; DROP EXTENSION IF EXISTS hstore").expect("drop");
    let e = expect_code(c.batch_execute("DROP EXTENSION hstore"), "42704");
    assert_eq!(message(&e), "extension \"hstore\" does not exist");
}

#[test]
fn casts_of_the_extension_types() {
    let (_db, mut c) = setup();
    install(&mut c);
    assert_eq!(
        rows(
            &mut c,
            "SELECT '7'::citext::integer::text, 7::citext::text, '2026-01-02'::date::citext::text, '{7}'::citext[]::integer[]::text, \
             'a=>1'::hstore::jsonb::text, ARRAY['a','1']::hstore::text, true::citext::text, 'pg_class'::citext::regclass::text"
        ),
        [["7", "7", "2026-01-02", "{7}", "{\"a\": \"1\"}", "\"a\"=>\"1\"", "true", "pg_class"]]
    );
    let e = expect_code(c.batch_execute("SELECT 'a=>1'::hstore::integer"), "42846");
    assert_eq!(message(&e), "cannot cast type hstore to integer");
    let e = expect_code(c.batch_execute("SELECT 'x'::citext::integer"), "22P02");
    assert_eq!(message(&e), "invalid input syntax for type integer: \"x\"");

    let casts = "SELECT count(*)::text FROM pg_cast WHERE 'citext'::regtype IN (castsource, casttarget)";
    assert_eq!(rows(&mut c, casts), [["8"]]);
    let e = expect_code(c.batch_execute("DROP CAST (citext AS text)"), "2BP01");
    assert_eq!(message(&e), "cannot drop cast from citext to text because extension citext requires it");
    let own = "SELECT count(*)::text FROM pg_cast WHERE oid >= 16384";
    assert_eq!(rows(&mut c, own), [["11"]]);
    c.batch_execute("DROP EXTENSION citext").expect("drop");
    assert_eq!(rows(&mut c, own), [["3"]]);
}

#[test]
fn pgcrypto_and_uuid_ossp() {
    let (_db, mut c) = setup();
    install(&mut c);
    assert_eq!(
        rows(
            &mut c,
            "SELECT encode(digest('abc', 'sha256'), 'hex'), encode(digest('abc', 'sha1'), 'hex'), encode(hmac('data', 'key', 'sha1'), 'hex')"
        ),
        [[
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            "104152c5bfdca07bc633eebd46199f0255c9f49d"
        ]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT encode(digest('', 'sha1'), 'hex'), encode(digest(repeat('a', 56), 'sha1'), 'hex'), encode(digest(repeat('a', 64), 'sha1'), 'hex')"
        ),
        [[
            "da39a3ee5e6b4b0d3255bfef95601890afd80709",
            "c2db330f6083854c99d4b5bfb6e8f29f201be699",
            "0098ba824b5c16427bd7a1122a5a442a25ec644d"
        ]]
    );
    let e = expect_code(c.batch_execute("SELECT digest('x', 'nope')"), "22023");
    assert_eq!(message(&e), "Cannot use \"nope\": No such hash algorithm");
    assert_eq!(rows(&mut c, "SELECT crypt('pw', '$1$abcdefgh$')"), [["$1$abcdefgh$IQtUouv7y7Q9dRWkQEPCc."]]);
    // A bcrypt hash verifies with crypt(password, hash), as applications check passwords.
    assert_eq!(
        rows(&mut c, "SELECT crypt('hunter2', h) = h, crypt('wrong', h) = h FROM (SELECT crypt('hunter2', gen_salt('bf', 4)) AS h) s"),
        [["t", "f"]]
    );
    assert_eq!(rows(&mut c, "SELECT length(gen_random_bytes(16)), substr(gen_salt('bf'), 1, 7)"), [["16", "$2a$06$"]]);
    assert_eq!(
        rows(
            &mut c,
            "SELECT uuid_generate_v5(uuid_ns_url(), 'https://example.com'), uuid_generate_v3(uuid_ns_dns(), 'example.com'), uuid_nil()"
        ),
        [["4fd35a71-71ef-5a55-a9d9-aa75c889a6d0", "9073926b-929f-31c2-abc9-fad77ae3e8eb", "00000000-0000-0000-0000-000000000000"]]
    );
    assert_eq!(rows(&mut c, "SELECT uuid_generate_v4() <> uuid_generate_v4(), substr(uuid_generate_v1()::text, 15, 1)"), [["t", "1"]]);
}

#[test]
fn citext_trgm_and_hstore() {
    let (_db, mut c) = setup();
    install(&mut c);
    c.batch_execute("CREATE TABLE members (email citext PRIMARY KEY); INSERT INTO members VALUES ('Alice@Example.com')").expect("setup");
    assert_eq!(rows(&mut c, "SELECT email FROM members WHERE email = 'alice@example.COM'"), [["Alice@Example.com"]]);
    expect_code(c.batch_execute("INSERT INTO members VALUES ('ALICE@example.com')"), "23505");
    assert_eq!(
        rows(
            &mut c,
            "SELECT 'ABC'::citext = 'abc'::citext, 'a'::citext < 'B'::citext, 'abc'::citext LIKE 'A%', pg_typeof('x'::citext)::text"
        ),
        [["t", "t", "t", "citext"]]
    );
    assert_eq!(
        rows(&mut c, "SELECT similarity('word', 'words'), word_similarity('word', 'two words'), 'postgres' % 'postgre', show_trgm('cat')"),
        [["0.5714286", "0.8", "t", "{\"  c\",\" ca\",\"at \",cat}"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT 'a=>1, b=>2'::hstore -> 'b', 'a=>1, b=>2'::hstore ? 'a', 'a=>1'::hstore || 'c=>3'::hstore, akeys('x=>1, y=>2'::hstore), hstore('k', 'v')"
        ),
        [["2", "t", "\"a\"=>\"1\", \"c\"=>\"3\"", "{x,y}", "\"k\"=>\"v\""]]
    );
    assert_eq!(
        rows(&mut c, "SELECT 'b=>2, a=>1, a=>3'::hstore, hstore_to_jsonb('a=>1, b=>NULL')"),
        [["\"a\"=>\"1\", \"b\"=>\"2\"", "{\"a\": \"1\", \"b\": null}"]]
    );
}

/// Functions marked DEPENDS ON EXTENSION go with the extension, but what depends on them
/// (column defaults, triggers) blocks DROP EXTENSION unless CASCADE drops it too (#234).
#[test]
fn drop_extension_checks_dependents_of_member_functions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION hstore;
         CREATE FUNCTION xdf() RETURNS int LANGUAGE sql AS 'select 1';
         ALTER FUNCTION xdf() DEPENDS ON EXTENSION hstore;
         CREATE TABLE xdt (id int DEFAULT xdf());
         CREATE FUNCTION xdtf() RETURNS trigger LANGUAGE plpgsql AS 'begin return new; end';
         ALTER FUNCTION xdtf() DEPENDS ON EXTENSION hstore;
         CREATE TABLE xdu (id int);
         CREATE TRIGGER xdtr BEFORE INSERT ON xdu FOR EACH ROW EXECUTE FUNCTION xdtf()",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP EXTENSION hstore"), "2BP01");
    let db = e.as_db_error().expect("db error");
    assert_eq!(db.message(), "cannot drop extension hstore because other objects depend on it");
    assert_eq!(
        db.detail(),
        Some("default value for column id of table xdt depends on function xdf()\ntrigger xdtr on table xdu depends on function xdtf()")
    );
    assert_eq!(db.hint(), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    c.batch_execute("DROP EXTENSION hstore CASCADE").expect("cascade");
    assert_eq!(
        rows(
            &mut c,
            "SELECT (SELECT count(*) FROM pg_trigger WHERE tgname = 'xdtr'), (SELECT count(*) FROM pg_proc WHERE proname IN ('xdf', 'xdtf')),
                    (SELECT count(*) FROM information_schema.columns WHERE table_name = 'xdt' AND column_default IS NOT NULL)"
        ),
        [["0", "0", "0"]]
    );
    c.batch_execute("INSERT INTO xdu VALUES (1); INSERT INTO xdt DEFAULT VALUES").expect("tables still work");
}

/// DROP EXTENSION ... CASCADE reports every dependent in one notice: "drop cascades to N
/// other objects" with the list as DETAIL (#236).
#[test]
fn drop_extension_cascade_notice_lists_dependents() {
    use std::sync::{Arc, Mutex};
    let (db, mut c) = setup();
    type Seen = Vec<(String, Option<String>)>;
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let sink = Arc::clone(&seen);
    let mut cfg: postgres::Config = db.conninfo().parse().expect("conninfo");
    cfg.notice_callback(move |n| sink.lock().expect("lock").push((n.message().to_owned(), n.detail().map(str::to_owned))));
    let mut c2 = cfg.connect(postgres::NoTls).expect("connect");
    c.batch_execute("CREATE EXTENSION hstore; CREATE TABLE xcn1 (a int, h hstore); CREATE TABLE xcn2 (h hstore, b int)").expect("setup");
    c2.batch_execute("DROP EXTENSION hstore CASCADE").expect("cascade");
    let got = seen.lock().expect("lock").clone();
    assert_eq!(
        got,
        [(
            "drop cascades to 2 other objects".to_owned(),
            Some("drop cascades to column h of table xcn1\ndrop cascades to column h of table xcn2".to_owned())
        )]
    );
    c.batch_execute("DROP TABLE xcn1, xcn2").expect("cleanup");
}

/// An index, a constraint or a range type that uses an operator class of an extension keeps it, and goes with it under
/// CASCADE (#210).
#[test]
fn an_extension_takes_what_uses_its_operator_classes() {
    use std::sync::{Arc, Mutex};
    let (db, mut c) = setup();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let mut cfg: postgres::Config = db.conninfo().parse().expect("conninfo");
    cfg.notice_callback(move |n| sink.lock().expect("lock").push(n.detail().unwrap_or(n.message()).to_owned()));
    let mut c2 = cfg.connect(postgres::NoTls).expect("connect");
    c.batch_execute(
        "CREATE EXTENSION btree_gist; CREATE EXTENSION btree_gin; CREATE EXTENSION pg_trgm; CREATE EXTENSION citext;
         CREATE TABLE xoc (n int, r int4range, x text, CONSTRAINT xoc_x EXCLUDE USING gist (n WITH =, r WITH &&));
         CREATE TABLE xow (n int, r int4range, PRIMARY KEY (n, r WITHOUT OVERLAPS));
         CREATE INDEX xoc_n ON xoc USING gist (n);
         CREATE INDEX xoc_gin ON xoc USING gin (n, x gin_trgm_ops);
         CREATE INDEX xoc_c ON xoc ((x::citext));
         CREATE INDEX xoc_cp ON xoc ((x::citext) citext_pattern_ops);
         CREATE TYPE xor AS RANGE (subtype = citext)",
    )
    .expect("setup");
    for (extension, users) in [
        ("pg_trgm", &[("index xoc_gin", "gin_trgm_ops", "gin")] as &[_]),
        ("btree_gin", &[("index xoc_gin", "int4_ops", "gin")]),
        (
            "btree_gist",
            &[
                ("constraint xoc_x on table xoc", "gist_int4_ops", "gist"),
                ("constraint xow_pkey on table xow", "gist_int4_ops", "gist"),
                ("index xoc_n", "gist_int4_ops", "gist"),
            ],
        ),
        (
            "citext",
            &[("index xoc_c", "citext_ops", "btree"), ("type xor", "citext_ops", "btree"), ("index xoc_cp", "citext_pattern_ops", "btree")],
        ),
    ] {
        let e = expect_code(c.batch_execute(&format!("DROP EXTENSION {extension}")), "2BP01");
        let on =
            |(user, class, method): &(&str, &str, &str)| format!("{user} depends on operator class {class} for access method {method}");
        let detail = users.iter().map(on).collect::<Vec<_>>().join("\n");
        assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some(detail.as_str()), "{extension}");
    }
    for (extension, notice) in [
        ("pg_trgm", "drop cascades to index xoc_gin"),
        (
            "btree_gist",
            "drop cascades to constraint xoc_x on table xoc\ndrop cascades to constraint xow_pkey on table xow\ndrop cascades to index xoc_n",
        ),
        ("citext", "drop cascades to index xoc_c\ndrop cascades to type xor\ndrop cascades to index xoc_cp"),
    ] {
        c2.batch_execute(&format!("DROP EXTENSION {extension} CASCADE")).expect(extension);
        assert_eq!(seen.lock().expect("lock").drain(..).collect::<Vec<_>>(), [notice], "{extension}");
    }
    c.batch_execute("DROP EXTENSION btree_gin").expect("its index went with pg_trgm");
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM pg_index WHERE indrelid IN ('xoc'::regclass, 'xow'::regclass)"), [["0"]]);
    c.batch_execute("INSERT INTO xoc VALUES (1, '[1,5)', 'a'), (1, '[1,5)', 'a')").expect("no constraint is left");
}

/// The error's DETAIL and the notice of CASCADE name the operators and functions, in PostgreSQL's order.
#[test]
fn an_extension_takes_what_uses_its_operators() {
    use std::sync::{Arc, Mutex};
    let (db, mut c) = setup();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let mut cfg: postgres::Config = db.conninfo().parse().expect("conninfo");
    cfg.notice_callback(move |n| sink.lock().expect("lock").push(n.detail().unwrap_or(n.message()).to_owned()));
    let mut c2 = cfg.connect(postgres::NoTls).expect("connect");
    c.batch_execute(
        "CREATE EXTENSION pg_trgm; CREATE EXTENSION citext; CREATE EXTENSION intarray;
         CREATE TABLE xop (a citext, x text, i int[], CONSTRAINT xop_c CHECK (x % 'c'));
         CREATE VIEW xop_f AS SELECT similarity(x, 'a') AS s FROM xop;
         CREATE VIEW xop_w AS SELECT word_similarity(x, 'a') AS s, x % 'b' AS b FROM xop;
         CREATE INDEX xop_i ON xop ((x <-> 'i'));
         CREATE INDEX xop_g ON xop USING gin (x gin_trgm_ops);
         CREATE VIEW xop_o AS SELECT x FROM xop ORDER BY a;
         CREATE VIEW xop_e AS SELECT a = 'e' AS e FROM xop;
         CREATE VIEW xop_r AS SELECT replace(a, 'b', 'c') AS r FROM xop;
         CREATE VIEW xop_a AS SELECT i && '{1}' AS a FROM xop;
         CREATE VIEW xop_n AS SELECT x = 'a' AS e, 5 % 3 AS m, x LIKE 'b' AS l FROM xop",
    )
    .expect("setup");
    for (extension, users) in [
        (
            "pg_trgm",
            &[
                ("view xop_f", "function similarity(text,text)"),
                ("constraint xop_c on table xop", "operator %(text,text)"),
                ("view xop_w", "function word_similarity(text,text)"),
                ("index xop_i", "operator <->(text,text)"),
                ("index xop_g", "operator class gin_trgm_ops for access method gin"),
            ] as &[_],
        ),
        ("intarray", &[("view xop_a", "operator &&(integer[],integer[])")]),
        (
            "citext",
            &[
                ("column a of table xop", "type citext"),
                ("view xop_e", "operator =(citext,citext)"),
                ("view xop_o", "operator <(citext,citext)"),
                ("view xop_r", "function replace(citext,citext,citext)"),
            ],
        ),
    ] {
        let e = expect_code(c.batch_execute(&format!("DROP EXTENSION {extension}")), "2BP01");
        let detail = users.iter().map(|(user, on)| format!("{user} depends on {on}")).collect::<Vec<_>>().join("\n");
        assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some(detail.as_str()), "{extension}");
        c2.batch_execute(&format!("BEGIN; DROP EXTENSION {extension} CASCADE; ROLLBACK")).expect(extension);
        let notice = users.iter().map(|(user, _)| format!("drop cascades to {user}")).collect::<Vec<_>>().join("\n");
        assert_eq!(seen.lock().expect("lock").drain(..).collect::<Vec<_>>(), [notice], "{extension}");
    }
    c.batch_execute("DROP EXTENSION pg_trgm, intarray, citext CASCADE").expect("drop");
    let left = rows(&mut c, "SELECT relname::text FROM pg_class WHERE relname LIKE 'xop%' ORDER BY 1");
    assert_eq!(left, [["xop"], ["xop_n"]]);
}

fn extension_row(c: &mut postgres::Client, name: &str) -> Vec<Vec<String>> {
    rows(
        c,
        &format!("SELECT extversion, extnamespace::regnamespace::text, extrelocatable::text FROM pg_extension WHERE extname = '{name}'"),
    )
}

#[test]
fn alter_extension_update() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE EXTENSION citext VERSION '1.4'").expect("create");
    assert_eq!(extension_row(&mut c, "citext"), [["1.4", "public", "true"]]);
    // UPDATE without TO goes to the default version; again it is a notice, not an error.
    c.batch_execute("ALTER EXTENSION citext UPDATE").expect("update");
    assert_eq!(extension_row(&mut c, "citext")[0][0], "1.8");
    c.batch_execute("ALTER EXTENSION citext UPDATE; ALTER EXTENSION citext UPDATE TO '1.8'").expect("already current");
    for target in ["1.5", "9.9", "1.1"] {
        let e = expect_code(c.batch_execute(&format!("ALTER EXTENSION citext UPDATE TO '{target}'")), "22023");
        assert_eq!(message(&e), format!("extension \"citext\" has no update path from version \"1.8\" to version \"{target}\""));
    }
    c.batch_execute("DROP EXTENSION citext; CREATE EXTENSION hstore VERSION '1.5'").expect("hstore");
    c.batch_execute("ALTER EXTENSION hstore UPDATE TO '1.7'").expect("explicit target");
    assert_eq!(extension_row(&mut c, "hstore")[0][0], "1.7");
    let e = expect_code(c.batch_execute("ALTER EXTENSION no_such_extension UPDATE"), "42704");
    assert_eq!(message(&e), "extension \"no_such_extension\" does not exist");
    let e = expect_code(c.batch_execute("ALTER EXTENSION plpgsql UPDATE TO '1.1'"), "22023");
    assert_eq!(message(&e), "extension \"plpgsql\" has no update path from version \"1.0\" to version \"1.1\"");
}

#[test]
fn alter_extension_set_schema() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE EXTENSION citext; CREATE SCHEMA s1").expect("setup");
    c.batch_execute("ALTER EXTENSION citext SET SCHEMA s1").expect("move");
    assert_eq!(extension_row(&mut c, "citext"), [["1.8", "s1", "true"]]);
    c.batch_execute("ALTER EXTENSION citext SET SCHEMA s1").expect("same schema");
    let e = expect_code(c.batch_execute("ALTER EXTENSION citext SET SCHEMA nope"), "3F000");
    assert_eq!(message(&e), "schema \"nope\" does not exist");
    let e = expect_code(c.batch_execute("ALTER EXTENSION plpgsql SET SCHEMA s1"), "0A000");
    assert_eq!(message(&e), "extension \"plpgsql\" does not support SET SCHEMA");
    // Members move with the extension; one outside its schema blocks the move.
    c.batch_execute(
        "CREATE SCHEMA s2; CREATE TABLE s1.t1 (a int); CREATE SEQUENCE s1.q1; CREATE TYPE s1.ty1 AS ENUM ('a');
         ALTER EXTENSION citext ADD TABLE s1.t1; ALTER EXTENSION citext ADD SEQUENCE s1.q1; ALTER EXTENSION citext ADD TYPE s1.ty1",
    )
    .expect("members");
    c.batch_execute("ALTER EXTENSION citext SET SCHEMA s2").expect("move with members");
    assert_eq!(
        rows(&mut c, "SELECT relname, relnamespace::regnamespace::text FROM pg_class WHERE relname IN ('t1', 'q1') ORDER BY 1"),
        [["q1", "s2"], ["t1", "s2"]]
    );
    assert_eq!(rows(&mut c, "SELECT typnamespace::regnamespace::text FROM pg_type WHERE typname = 'ty1'"), [["s2"]]);
    c.batch_execute("CREATE TABLE public.outside (a int); ALTER EXTENSION citext ADD TABLE public.outside").expect("outside");
    let e = expect_code(c.batch_execute("ALTER EXTENSION citext SET SCHEMA s1"), "0A000");
    assert_eq!(message(&e), "extension \"citext\" does not support SET SCHEMA");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("table outside is not in the extension's schema \"s2\""));
}

#[test]
fn alter_extension_members() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION hstore; CREATE EXTENSION citext; CREATE SCHEMA s1; CREATE TABLE t1 (a serial PRIMARY KEY);
         CREATE TABLE s1.t2 (a int); CREATE VIEW v1 AS SELECT 1 AS a; CREATE MATERIALIZED VIEW mv1 AS SELECT 1 AS a;
         CREATE DOMAIN d1 AS int; CREATE TYPE ty1 AS ENUM ('a'); CREATE SEQUENCE q1; CREATE SCHEMA s2;
         CREATE FUNCTION f1(int, text) RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE PROCEDURE p1() LANGUAGE sql AS 'SELECT 1'",
    )
    .expect("setup");
    // The member must be of the named kind.
    for (sql, msg) in [
        ("ALTER EXTENSION hstore ADD TABLE v1", "\"v1\" is not a table"),
        ("ALTER EXTENSION hstore ADD VIEW t1", "\"t1\" is not a view"),
        ("ALTER EXTENSION hstore ADD MATERIALIZED VIEW v1", "\"v1\" is not a materialized view"),
        ("ALTER EXTENSION hstore ADD DOMAIN ty1", "\"ty1\" is not a domain"),
        ("ALTER EXTENSION hstore ADD FUNCTION p1()", "p1() is not a function"),
        ("ALTER EXTENSION hstore ADD PROCEDURE f1(int, text)", "f1(integer, text) is not a procedure"),
    ] {
        assert_eq!(message(&expect_code(c.batch_execute(sql), "42809")), msg, "{sql}");
    }
    let e = expect_code(c.batch_execute("ALTER EXTENSION hstore ADD TABLE nope"), "42P01");
    assert_eq!(message(&e), "relation \"nope\" does not exist");
    let e = expect_code(c.batch_execute("ALTER EXTENSION hstore ADD FUNCTION nope()"), "42883");
    assert_eq!(message(&e), "function nope() does not exist");
    let e = expect_code(c.batch_execute("ALTER EXTENSION hstore ADD SCHEMA nope"), "3F000");
    assert_eq!(message(&e), "schema \"nope\" does not exist");
    let e = expect_code(c.batch_execute("ALTER EXTENSION nope ADD TABLE t1"), "42704");
    assert_eq!(message(&e), "extension \"nope\" does not exist");

    c.batch_execute(
        "ALTER EXTENSION hstore ADD TABLE t1; ALTER EXTENSION hstore ADD TABLE s1.t2; ALTER EXTENSION hstore ADD VIEW v1;
         ALTER EXTENSION hstore ADD MATERIALIZED VIEW mv1; ALTER EXTENSION hstore ADD DOMAIN d1; ALTER EXTENSION hstore ADD TYPE ty1;
         ALTER EXTENSION hstore ADD SEQUENCE q1; ALTER EXTENSION hstore ADD SCHEMA s2; ALTER EXTENSION hstore ADD FUNCTION f1(int, text);
         ALTER EXTENSION hstore ADD PROCEDURE p1()",
    )
    .expect("add members");
    for (sql, msg) in [
        ("ALTER EXTENSION hstore ADD TABLE t1", "table t1 is already a member of extension \"hstore\""),
        ("ALTER EXTENSION citext ADD TABLE t1", "table t1 is already a member of extension \"hstore\""),
        ("ALTER EXTENSION hstore ADD TABLE s1.t2", "table s1.t2 is already a member of extension \"hstore\""),
        ("ALTER EXTENSION hstore ADD MATERIALIZED VIEW mv1", "materialized view mv1 is already a member of extension \"hstore\""),
        ("ALTER EXTENSION hstore ADD TYPE d1", "type d1 is already a member of extension \"hstore\""),
        ("ALTER EXTENSION hstore ADD SCHEMA s2", "schema s2 is already a member of extension \"hstore\""),
        ("ALTER EXTENSION hstore ADD FUNCTION f1", "function f1(integer,text) is already a member of extension \"hstore\""),
    ] {
        assert_eq!(message(&expect_code(c.batch_execute(sql), "55000")), msg, "{sql}");
    }
    // Dropping a member on its own is refused.
    for (sql, msg) in [
        ("DROP TABLE t1", "cannot drop table t1 because extension hstore requires it"),
        ("DROP TABLE s1.t2", "cannot drop table s1.t2 because extension hstore requires it"),
        ("DROP VIEW v1", "cannot drop view v1 because extension hstore requires it"),
        ("DROP MATERIALIZED VIEW mv1", "cannot drop materialized view mv1 because extension hstore requires it"),
        ("DROP DOMAIN d1", "cannot drop type d1 because extension hstore requires it"),
        ("DROP TYPE ty1", "cannot drop type ty1 because extension hstore requires it"),
        ("DROP SEQUENCE q1", "cannot drop sequence q1 because extension hstore requires it"),
        ("DROP SCHEMA s2", "cannot drop schema s2 because extension hstore requires it"),
        ("DROP FUNCTION f1(int, text)", "cannot drop function f1(integer,text) because extension hstore requires it"),
        ("DROP PROCEDURE p1()", "cannot drop function p1() because extension hstore requires it"),
    ] {
        let e = expect_code(c.batch_execute(sql), "2BP01");
        assert_eq!(message(&e), msg, "{sql}");
        assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("You can drop extension hstore instead."), "{sql}");
    }
    c.batch_execute("DROP TABLE IF EXISTS nope").expect("unrelated drop");
    // DROP ... removes the membership; the object can then be dropped.
    let e = expect_code(c.batch_execute("ALTER EXTENSION citext DROP TABLE t1"), "55000");
    assert_eq!(message(&e), "table t1 is not a member of extension \"citext\"");
    c.batch_execute("ALTER EXTENSION hstore DROP TABLE s1.t2; DROP TABLE s1.t2").expect("detach");
    c.batch_execute("ALTER EXTENSION hstore DROP VIEW v1").expect("detach view");
    let e = expect_code(c.batch_execute("ALTER EXTENSION hstore DROP VIEW v1"), "55000");
    assert_eq!(message(&e), "view v1 is not a member of extension \"hstore\"");
    c.batch_execute("DROP VIEW v1").expect("view");
    // DROP EXTENSION takes the remaining members with it.
    c.batch_execute("DROP EXTENSION hstore").expect("drop extension");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname IN ('t1', 't2', 'mv1', 'q1', 'v1', 't1_a_seq')"), [["0"]]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_type WHERE typname IN ('ty1', 'd1')"), [["0"]]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_proc WHERE proname IN ('f1', 'p1')"), [["0"]]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_namespace WHERE nspname = 's2'"), [["0"]]);
}

/// (message, detail) of a refused DROP.
fn refused(c: &mut postgres::Client, sql: &str) -> (String, String) {
    let e = expect_code(c.batch_execute(sql), "2BP01");
    let detail = e.as_db_error().and_then(|d| d.detail()).unwrap_or_default().to_owned();
    (message(&e), detail)
}

#[test]
fn dropping_what_a_member_depends_on_takes_the_extension() {
    let member = "ALTER EXTENSION hstore ADD";
    // (setup, the DROP without CASCADE, the object it names, the dependents it lists)
    let cases = [
        ("CREATE TABLE s1.t (a int)", "TABLE s1.t", "DROP SCHEMA s1", "schema s1", "extension hstore depends on schema s1"),
        (
            "CREATE TABLE s1.t (a int); CREATE TABLE u (h hstore, hs hstore[], k int)",
            "TABLE s1.t",
            "DROP SCHEMA s1",
            "schema s1",
            "extension hstore depends on schema s1\ncolumn hs of table u depends on type hstore[]\ncolumn h of table u depends on type hstore",
        ),
        (
            "CREATE TABLE t (a int); CREATE VIEW v AS SELECT a FROM t",
            "VIEW v",
            "DROP TABLE t",
            "table t",
            "extension hstore depends on table t",
        ),
        (
            "CREATE TABLE t (a int, b int); CREATE VIEW v AS SELECT a FROM t",
            "VIEW v",
            "ALTER TABLE t DROP COLUMN a",
            "column a of table t",
            "extension hstore depends on column a of table t",
        ),
        (
            "CREATE TYPE ty AS ENUM ('a'); CREATE FUNCTION f(ty) RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "FUNCTION f(ty)",
            "DROP TYPE ty",
            "type ty",
            "extension hstore depends on type ty",
        ),
        ("CREATE TABLE t (a serial)", "SEQUENCE t_a_seq", "DROP TABLE t", "table t", "extension hstore depends on table t"),
        (
            "CREATE TABLE p (a int) PARTITION BY LIST (a); CREATE TABLE c PARTITION OF p FOR VALUES IN (1)",
            "TABLE c",
            "DROP TABLE p",
            "table p",
            "extension hstore depends on table p",
        ),
    ];
    for (setup_sql, object, drop, named, detail) in cases {
        let (_db, mut c) = setup();
        c.batch_execute(&format!("CREATE SCHEMA s1; CREATE EXTENSION hstore; {setup_sql}; {member} {object}")).expect(setup_sql);
        let expected = format!("cannot drop {named} because other objects depend on it");
        assert_eq!(refused(&mut c, drop), (expected, detail.to_owned()), "{setup_sql}");
        c.batch_execute(&format!("{drop} CASCADE")).expect(setup_sql);
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_extension WHERE extname = 'hstore'"), [["0"]], "{setup_sql}");
    }
}

#[test]
fn an_extension_dropped_by_a_cascade_takes_its_other_members() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s1; CREATE SCHEMA s2; CREATE EXTENSION hstore; CREATE EXTENSION citext; CREATE TABLE s1.t (a int);
         CREATE TABLE s2.other (a int); CREATE TABLE u (h hstore, k int); CREATE TABLE s2.free (a int);
         ALTER EXTENSION hstore ADD TABLE s1.t; ALTER EXTENSION hstore ADD TABLE s2.other",
    )
    .expect("setup");
    c.batch_execute("DROP SCHEMA s1 CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT extname FROM pg_extension WHERE extname <> 'plpgsql'"), [["citext"]]);
    assert_eq!(rows(&mut c, "SELECT relname FROM pg_class WHERE relname IN ('t', 'other', 'u', 'free') ORDER BY 1"), [["free"], ["u"]]);
    assert_eq!(
        rows(&mut c, "SELECT attname FROM pg_attribute WHERE attrelid = 'u'::regclass AND attnum > 0 AND NOT attisdropped"),
        [["k"]]
    );
    // The schema an extension is installed in takes it along too.
    c.batch_execute("CREATE EXTENSION pg_trgm SCHEMA s2").expect("install");
    let (message, _) = refused(&mut c, "DROP SCHEMA s2");
    assert_eq!(message, "cannot drop schema s2 because other objects depend on it");
    c.batch_execute("DROP SCHEMA s2 CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_extension WHERE extname = 'pg_trgm'"), [["0"]]);
}

#[test]
fn create_extension_refuses_versions_it_cannot_install() {
    let (_db, mut c) = setup();
    for v in ["bogus", "1.3", "9.9"] {
        let e = expect_code(c.batch_execute(&format!("CREATE EXTENSION citext VERSION '{v}'")), "22023");
        assert_eq!(message(&e), format!("extension \"citext\" has no installation script nor update path for version \"{v}\""));
    }
    for (v, detail) in [
        ("", "Version names must not be empty."),
        ("1--2", "Version names must not contain \"--\"."),
        ("1.8-", "Version names must not begin or end with \"-\"."),
        ("a/b", "Version names must not contain directory separator characters."),
    ] {
        let e = expect_code(c.batch_execute(&format!("CREATE EXTENSION citext VERSION '{v}'")), "22023");
        assert_eq!(message(&e), format!("invalid extension version name: \"{v}\""));
        assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some(detail));
    }
    c.batch_execute("CREATE EXTENSION citext VERSION '1.6'").expect("a shipped version");
    assert_eq!(rows(&mut c, "SELECT version FROM pg_available_extension_versions WHERE name = 'citext' AND installed"), [["1.6"]]);
}

/// The columns of an extension's types go with their constraints, indexes, generated columns and
/// the views over them, so the tables stay usable.
#[test]
fn an_extension_dropped_by_a_cascade_takes_what_uses_its_columns() {
    for drop in ["DROP SCHEMA ext CASCADE", "DROP EXTENSION citext CASCADE"] {
        let (_db, mut c) = setup();
        c.batch_execute(
            "CREATE SCHEMA ext; CREATE EXTENSION citext SCHEMA ext; SET search_path = public, ext;
             CREATE TABLE u (k int, email citext CHECK (email <> ''), g text GENERATED ALWAYS AS (email::text) STORED);
             CREATE INDEX u_email ON u (email); CREATE VIEW v AS SELECT email FROM u; CREATE VIEW w AS SELECT * FROM v;
             CREATE MATERIALIZED VIEW mv AS SELECT k, email FROM u;
             CREATE TABLE f (a citext PRIMARY KEY, z int); CREATE TABLE r (a citext REFERENCES f, z int);
             CREATE TABLE p (a citext, id serial) PARTITION BY LIST (a); CREATE TABLE p1 PARTITION OF p FOR VALUES IN ('x');
             CREATE VIEW pv AS SELECT id FROM p",
        )
        .expect("setup");
        c.batch_execute(drop).expect(drop);
        c.batch_execute("INSERT INTO u (k) VALUES (1); INSERT INTO f (z) VALUES (1); INSERT INTO r (z) VALUES (2)").expect(drop);
        assert_eq!(
            rows(&mut c, "SELECT relname FROM pg_class WHERE relnamespace = 'public'::regnamespace ORDER BY relname COLLATE \"C\""),
            [["f"], ["r"], ["u"]],
            "{drop}"
        );
        assert_eq!(
            rows(
                &mut c,
                "SELECT attrelid::regclass::text, attname FROM pg_attribute WHERE attrelid IN ('f'::regclass, 'r'::regclass, 'u'::regclass)
                 AND attnum > 0 AND NOT attisdropped ORDER BY 1"
            ),
            [["f", "z"], ["r", "z"], ["u", "k"]],
            "{drop}"
        );
        assert_eq!(
            rows(&mut c, "SELECT count(*) FROM pg_constraint WHERE conrelid IN ('f'::regclass, 'r'::regclass, 'u'::regclass)"),
            [["0"]]
        );
    }
}

/// What calls a member function goes with the extension, so the tables stay usable.
#[test]
fn an_extension_dropped_by_a_cascade_takes_what_calls_its_functions() {
    for drop in ["DROP SCHEMA ext CASCADE", "DROP EXTENSION hstore CASCADE"] {
        let (_db, mut c) = setup();
        c.batch_execute(
            "CREATE SCHEMA ext; CREATE EXTENSION hstore SCHEMA ext; CREATE SCHEMA app;
             CREATE FUNCTION app.f() RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1';
             CREATE FUNCTION app.g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
             CREATE FUNCTION app.h(a int DEFAULT app.f()) RETURNS int LANGUAGE sql AS 'SELECT $1';
             CREATE DOMAIN app.d AS int CHECK (app.g(VALUE) > 0);
             CREATE TABLE app.u (k int, a int DEFAULT app.f(), b int CHECK (app.g(b) > 0), h int DEFAULT app.h(), n int DEFAULT 7,
                                 g int GENERATED ALWAYS AS (app.g(k)) STORED, d app.d, CHECK (k > 0));
             CREATE INDEX u_expr ON app.u (app.g(k)); CREATE INDEX u_pred ON app.u (k) WHERE app.g(k) > 0; CREATE INDEX u_plain ON app.u (k);
             CREATE TABLE app.p (a int CHECK (app.g(a) > 0), b int DEFAULT app.f()); CREATE TABLE app.c () INHERITS (app.p);
             CREATE TABLE app.q (a int CHECK (app.g(a) > 0)) PARTITION BY LIST (a); CREATE TABLE app.q1 PARTITION OF app.q DEFAULT;
             CREATE INDEX q_expr ON app.q (app.g(a)); CREATE VIEW app.v AS SELECT app.f() AS x;
             ALTER EXTENSION hstore ADD FUNCTION app.f(); ALTER EXTENSION hstore ADD FUNCTION app.g(int)",
        )
        .expect("setup");
        c.batch_execute(drop).expect(drop);
        c.batch_execute(
            "INSERT INTO app.u (k, a, b, d) VALUES (1, 2, -1, -1); INSERT INTO app.p (a) VALUES (-1); INSERT INTO app.c (a) VALUES (-1);
             INSERT INTO app.q VALUES (-1)",
        )
        .expect(drop);
        assert_eq!(rows(&mut c, "SELECT k, a, b, h IS NULL, n, d FROM app.u"), [["1", "2", "-1", "t", "7", "-1"]], "{drop}");
        assert_eq!(
            rows(&mut c, "SELECT relname FROM pg_class WHERE relnamespace = 'app'::regnamespace ORDER BY relname COLLATE \"C\""),
            [["c"], ["p"], ["q"], ["q1"], ["u"], ["u_plain"]],
            "{drop}"
        );
        assert_eq!(
            rows(&mut c, "SELECT count(*) FROM pg_attrdef WHERE adrelid IN ('app.u'::regclass, 'app.p'::regclass)"),
            [["1"]],
            "{drop}"
        );
        assert_eq!(rows(&mut c, "SELECT conname FROM pg_constraint WHERE connamespace = 'app'::regnamespace"), [["u_k_check"]], "{drop}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_proc WHERE pronamespace = 'app'::regnamespace"), [["0"]], "{drop}");
    }
}

/// So do exclusion constraints, domains, partitioned tables, triggers, policies and statistics
/// objects whose expressions call one.
#[test]
fn an_extension_dropped_by_a_cascade_takes_every_kind_of_caller() {
    for drop in ["DROP SCHEMA ext CASCADE", "DROP EXTENSION hstore CASCADE"] {
        let (_db, mut c) = setup();
        c.batch_execute(
            "CREATE SCHEMA ext; CREATE EXTENSION hstore SCHEMA ext; CREATE SCHEMA app;
             CREATE FUNCTION app.g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
             CREATE FUNCTION app.tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
             CREATE DOMAIN app.dd AS int DEFAULT app.g(1); CREATE DOMAIN app.dd2 AS app.dd; CREATE DOMAIN app.plain AS int DEFAULT 5;
             CREATE TABLE app.x (k int, CONSTRAINT x_ex EXCLUDE USING btree (app.g(k) WITH =));
             CREATE TABLE app.xw (k int, CONSTRAINT xw_ex EXCLUDE USING btree (k WITH =) WHERE (app.g(k) > 0));
             CREATE TABLE app.y (k int, d app.dd, e app.dd2, a app.dd[], p app.plain);
             CREATE TABLE app.z (k int) PARTITION BY LIST (app.g(k)); CREATE TABLE app.z1 PARTITION OF app.z DEFAULT;
             CREATE TABLE app.w (k int); CREATE TABLE app.wp (k int) PARTITION BY LIST (k); CREATE TABLE app.wp1 PARTITION OF app.wp DEFAULT;
             CREATE TRIGGER w_when BEFORE INSERT ON app.w FOR EACH ROW WHEN (app.g(NEW.k) > 0) EXECUTE FUNCTION app.tf();
             CREATE TRIGGER w_plain BEFORE INSERT ON app.w FOR EACH ROW WHEN (NEW.k > 0) EXECUTE FUNCTION app.tf();
             CREATE TRIGGER wp_when BEFORE INSERT ON app.wp FOR EACH ROW WHEN (app.g(NEW.k) > 0) EXECUTE FUNCTION app.tf();
             CREATE TABLE app.r (k int); ALTER TABLE app.r ENABLE ROW LEVEL SECURITY; ALTER TABLE app.r FORCE ROW LEVEL SECURITY;
             CREATE POLICY r_using ON app.r USING (app.g(k) > 0); CREATE POLICY r_check ON app.r FOR INSERT WITH CHECK (app.g(k) > 0);
             CREATE POLICY r_sub ON app.r USING (EXISTS (SELECT app.g(1))); CREATE POLICY r_plain ON app.r USING (true);
             CREATE STATISTICS app.st ON app.g(k), (k + 1) FROM app.w; CREATE STATISTICS app.st_plain ON (k + 1), (k + 2) FROM app.w;
             DROP ROLE IF EXISTS ext_caller; CREATE ROLE ext_caller; GRANT USAGE ON SCHEMA app TO ext_caller; GRANT ALL ON app.r TO ext_caller;
             ALTER EXTENSION hstore ADD FUNCTION app.g(int)",
        )
        .expect("setup");
        c.batch_execute(drop).expect(drop);
        c.batch_execute(
            "INSERT INTO app.x VALUES (1), (1); INSERT INTO app.xw VALUES (1), (1); INSERT INTO app.y (k) VALUES (1);
             INSERT INTO app.w VALUES (1); INSERT INTO app.wp VALUES (1);
             SET ROLE ext_caller; INSERT INTO app.r VALUES (1); SELECT * FROM app.r; RESET ROLE",
        )
        .expect(drop);
        assert_eq!(rows(&mut c, "SELECT * FROM app.y"), [["1", "5"]], "{drop}");
        assert_eq!(
            rows(&mut c, "SELECT relname FROM pg_class WHERE relnamespace = 'app'::regnamespace ORDER BY relname COLLATE \"C\""),
            [["r"], ["w"], ["wp"], ["wp1"], ["x"], ["xw"], ["y"]],
            "{drop}"
        );
        let left = [
            ("SELECT tgname FROM pg_trigger", "w_plain"),
            ("SELECT polname FROM pg_policy", "r_plain"),
            ("SELECT stxname FROM pg_statistic_ext", "st_plain"),
            ("SELECT typname FROM pg_type WHERE typtype = 'd' AND typnamespace = 'app'::regnamespace", "plain"),
        ];
        for (query, name) in left {
            assert_eq!(rows(&mut c, query), [[name]], "{drop}: {query}");
        }
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_constraint WHERE connamespace = 'app'::regnamespace"), [["0"]], "{drop}");
        c.batch_execute("DROP SCHEMA app CASCADE; DROP ROLE ext_caller").expect("clean up");
    }
}

/// DROP COLUMN takes the copies of the children and partitions that inherited it, and so the
/// extension whose member reads one of those.
#[test]
fn dropping_a_parents_column_reaches_members_over_its_children() {
    let cases = [
        ("CREATE TABLE t (a int, b int); CREATE TABLE c () INHERITS (t)", true),
        (
            "CREATE TABLE t (a int, b int); CREATE TABLE c1 () INHERITS (t); CREATE TABLE c2 () INHERITS (t); CREATE TABLE c () INHERITS (c1, c2)",
            true,
        ),
        ("CREATE TABLE t (a int, b int) PARTITION BY LIST (b); CREATE TABLE c PARTITION OF t FOR VALUES IN (1)", true),
        // Its own definition of the column stays.
        ("CREATE TABLE t (a int, b int); CREATE TABLE c (a int) INHERITS (t)", false),
    ];
    for (tables, reached) in cases {
        let (_db, mut c) = setup();
        c.batch_execute(&format!("CREATE EXTENSION hstore; {tables}; CREATE VIEW v AS SELECT a FROM c; ALTER EXTENSION hstore ADD VIEW v"))
            .expect(tables);
        if reached {
            assert_eq!(
                refused(&mut c, "ALTER TABLE t DROP COLUMN a"),
                (
                    "cannot drop desired object(s) because other objects depend on them".to_owned(),
                    "extension hstore depends on column a of table c".to_owned()
                ),
                "{tables}"
            );
        }
        c.batch_execute("ALTER TABLE t DROP COLUMN a CASCADE").expect(tables);
        let left = if reached { "0" } else { "1" };
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_extension WHERE extname = 'hstore'"), [[left]], "{tables}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname = 'v'"), [[left]], "{tables}");
    }
}

/// Only what calls the member itself goes: a call of another overload, or of a builtin of the
/// member's name, stays.
#[test]
fn an_extension_dropped_by_a_cascade_leaves_what_calls_another_overload() {
    // (the member's argument type, what stays: constraint, column with a default, tables)
    let cases = [("text", "x_k_check", "kd", ["x", "zk", "zk1"]), ("int", "x_s_check", "sd", ["x", "zs", "zs1"])];
    for (member, check, default, tables) in cases {
        for drop in ["DROP SCHEMA ext CASCADE", "DROP EXTENSION hstore CASCADE"] {
            let (_db, mut c) = setup();
            c.batch_execute(&format!(
                "CREATE SCHEMA ext; CREATE EXTENSION hstore SCHEMA ext; CREATE SCHEMA app;
                 CREATE FUNCTION app.g(text) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT length($1)';
                 CREATE FUNCTION app.g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
                 CREATE TABLE app.x (k int CHECK (app.g(k) > 0), s text CHECK (app.g(s) > 0),
                                     kd int DEFAULT app.g(5), sd int DEFAULT app.g('a'::text));
                 CREATE TABLE app.zk (k int) PARTITION BY LIST (app.g(k)); CREATE TABLE app.zk1 PARTITION OF app.zk DEFAULT;
                 CREATE TABLE app.zs (s text) PARTITION BY LIST (app.g(s)); CREATE TABLE app.zs1 PARTITION OF app.zs DEFAULT;
                 ALTER EXTENSION hstore ADD FUNCTION app.g({member})"
            ))
            .expect("setup");
            c.batch_execute(drop).expect(drop);
            c.batch_execute(&format!("INSERT INTO app.x (k, s) VALUES (1, 'a'); INSERT INTO app.{} VALUES ('1')", tables[1])).expect(drop);
            assert_eq!(
                rows(&mut c, "SELECT conname FROM pg_constraint WHERE connamespace = 'app'::regnamespace AND contype = 'c'"),
                [[check]],
                "{member}: {drop}"
            );
            assert_eq!(
                rows(
                    &mut c,
                    "SELECT attname FROM pg_attrdef JOIN pg_attribute ON attrelid = adrelid AND attnum = adnum WHERE adrelid = 'app.x'::regclass"
                ),
                [[default]],
                "{member}: {drop}"
            );
            assert_eq!(
                rows(&mut c, "SELECT relname FROM pg_class WHERE relnamespace = 'app'::regnamespace ORDER BY relname COLLATE \"C\""),
                tables.map(|t| [t]),
                "{member}: {drop}"
            );
        }
    }

    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION hstore; CREATE TYPE mood AS ENUM ('ok'); CREATE FUNCTION length(mood) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1';
         CREATE TABLE t (name text CHECK (length(name) > 0), n int DEFAULT length('ab'));
         CREATE TABLE log (k int);
         CREATE RULE r AS ON UPDATE TO t WHERE length(NEW.name) > 5 DO ALSO DELETE FROM log;
         ALTER EXTENSION hstore ADD FUNCTION length(mood); DROP EXTENSION hstore CASCADE; INSERT INTO t (name) VALUES ('a')",
    )
    .expect("a builtin of the member's name");
    expect_code(c.batch_execute("INSERT INTO t (name) VALUES ('')"), "23514");
    assert_eq!(rows(&mut c, "SELECT * FROM t"), [["a", "2"]]);
    assert_eq!(rows(&mut c, "SELECT rulename FROM pg_rules WHERE tablename = 't'"), [["r"]]);
}

/// A function whose SQL-standard body calls a member goes with the extension.
#[test]
fn an_extension_dropped_by_a_cascade_takes_bodies_that_call_a_member() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION hstore; CREATE FUNCTION g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
         CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT g(1); END; CREATE TABLE t (k int, d int DEFAULT f());
         ALTER EXTENSION hstore ADD FUNCTION g(int)",
    )
    .expect("setup");
    let (message, _) = refused(&mut c, "DROP EXTENSION hstore");
    assert_eq!(message, "cannot drop extension hstore because other objects depend on it");
    c.batch_execute("DROP EXTENSION hstore CASCADE; INSERT INTO t (k) VALUES (1)").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_proc WHERE proname IN ('f', 'g')"), [["0"]]);
    assert_eq!(rows(&mut c, "SELECT d IS NULL FROM t"), [["t"]]);
}

/// Extensions whose members use each other's go together.
#[test]
fn extensions_that_depend_on_each_other_go_together() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION hstore; CREATE EXTENSION citext; CREATE TABLE a (k int); CREATE TABLE b (k int);
         CREATE VIEW va AS SELECT k FROM b; CREATE VIEW vb AS SELECT k FROM a;
         ALTER EXTENSION hstore ADD TABLE a; ALTER EXTENSION hstore ADD VIEW va;
         ALTER EXTENSION citext ADD TABLE b; ALTER EXTENSION citext ADD VIEW vb",
    )
    .expect("setup");
    refused(&mut c, "DROP EXTENSION hstore");
    c.batch_execute("DROP EXTENSION hstore CASCADE").expect("cascade");
    assert_eq!(rows(&mut c, "SELECT extname FROM pg_extension"), [["plpgsql"]]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_class WHERE relname IN ('a', 'b', 'va', 'vb')"), [["0"]]);
}

/// A call that names its function through the search path is a call of the member too.
#[test]
fn an_extension_dropped_by_a_cascade_takes_callers_through_the_search_path() {
    for path in ["app, ext", "public"] {
        let (_db, mut c) = setup();
        c.batch_execute(&format!(
            "CREATE SCHEMA ext; CREATE SCHEMA app; CREATE EXTENSION hstore; SET search_path = app, ext;
             CREATE FUNCTION ext.g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
             CREATE FUNCTION ext.g(text) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1';
             CREATE TABLE x (k int CHECK (g(k) > 0), d int DEFAULT g(1), e int GENERATED ALWAYS AS (g(k)) STORED, EXCLUDE USING btree (g(k) WITH =),
                             s text CHECK (g(s) > 0));
             CREATE INDEX x_expr ON x (g(k));
             ALTER EXTENSION hstore ADD FUNCTION ext.g(int); SET search_path = {path}"
        ))
        .expect(path);
        c.batch_execute("DROP EXTENSION hstore CASCADE; SET search_path = app, ext").expect(path);
        c.batch_execute("INSERT INTO x (k, s) VALUES (-1, 'a'), (-1, 'b')").expect(path);
        assert_eq!(rows(&mut c, "SELECT k, d IS NULL, s FROM x ORDER BY s"), [["-1", "t", "a"], ["-1", "t", "b"]], "{path}");
        assert_eq!(rows(&mut c, "SELECT conname FROM pg_constraint WHERE conrelid = 'x'::regclass"), [["x_s_check"]], "{path}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_index WHERE indrelid = 'x'::regclass"), [["0"]], "{path}");
    }
}

/// A stored call means the function it was created with, also when the session that drops finds
/// another one of the same signature first.
#[test]
fn a_drop_from_another_search_path_finds_the_callers_of_the_right_function() {
    let schemas = "CREATE SCHEMA a; CREATE SCHEMA b; CREATE EXTENSION hstore; SET search_path = a;
         CREATE FUNCTION g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
         CREATE TABLE t (k int CHECK (g(k) > 0), d int DEFAULT g(1)); CREATE INDEX t_expr ON t (g(k));
         SET search_path = b; CREATE FUNCTION g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1'";
    let left = "SELECT (SELECT count(*) FROM pg_constraint WHERE conrelid = 'a.t'::regclass AND contype = 'c'),
         (SELECT count(*) FROM pg_attrdef WHERE adrelid = 'a.t'::regclass), (SELECT count(*) FROM pg_index WHERE indrelid = 'a.t'::regclass)";

    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE SCHEMA b; SET search_path = a; CREATE FUNCTION g(int) RETURNS int LANGUAGE sql AS 'SELECT $1';
         CREATE TABLE t (k int, d int DEFAULT g(1)); SET search_path = b; CREATE FUNCTION g(int) RETURNS int LANGUAGE sql AS 'SELECT $1'",
    )
    .expect("setup");
    expect_code(c.batch_execute("DROP FUNCTION a.g(int)"), "2BP01");
    c.batch_execute("DROP FUNCTION b.g(int); SET search_path = a; INSERT INTO t (k) VALUES (1)").expect("b.g has no callers");
    assert_eq!(rows(&mut c, "SELECT * FROM t"), [["1", "1"]]);
    c.batch_execute(
        "CREATE FUNCTION b.g(int) RETURNS int LANGUAGE sql AS 'SELECT $1'; SET search_path = b; DROP FUNCTION a.g(int) CASCADE;
         SET search_path = a; INSERT INTO t (k) VALUES (2)",
    )
    .expect("the default goes with a.g");
    assert_eq!(rows(&mut c, "SELECT k, d IS NULL FROM t ORDER BY k"), [["1", "f"], ["2", "t"]]);

    for (member, kept) in [("a", "0"), ("b", "1")] {
        let (_db, mut c) = setup();
        c.batch_execute(schemas).expect("setup");
        c.batch_execute(&format!("ALTER EXTENSION hstore ADD FUNCTION {member}.g(int); DROP EXTENSION hstore CASCADE")).expect(member);
        assert_eq!(rows(&mut c, left), [[kept; 3]], "{member}");
        c.batch_execute("SET search_path = a; INSERT INTO t (k) VALUES (1)").expect(member);
    }
}

/// A stored call means the function it was created with, also when the schema of its table has
/// another one of the same signature.
#[test]
fn a_drop_finds_the_callers_of_a_function_the_tables_schema_hides() {
    let functions = "CREATE SCHEMA app; CREATE FUNCTION public.g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
         CREATE FUNCTION app.g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';";

    let (_db, mut c) = setup();
    c.batch_execute(&format!("{functions} CREATE TABLE app.t (k int, d int DEFAULT g(1))")).expect("setup");
    expect_code(c.batch_execute("DROP FUNCTION g(int)"), "2BP01");
    c.batch_execute("INSERT INTO app.t (k) VALUES (1); DROP FUNCTION app.g(int); INSERT INTO app.t (k) VALUES (2)")
        .expect("app.g has no callers");
    c.batch_execute("DROP FUNCTION g(int) CASCADE; INSERT INTO app.t (k) VALUES (3)").expect("the default goes with public.g");
    assert_eq!(rows(&mut c, "SELECT k, d FROM app.t WHERE d IS NOT NULL ORDER BY k"), [["1", "1"], ["2", "1"]]);

    for (member, left) in [("public", "0"), ("app", "1")] {
        for path in ["public", "app", "app, public"] {
            let (_db, mut c) = setup();
            c.batch_execute(&format!(
                "{functions} CREATE EXTENSION hstore;
                 CREATE FUNCTION app.tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
                 CREATE DOMAIN app.dd AS int DEFAULT g(1); CREATE DOMAIN app.dc AS int CHECK (g(VALUE) > 0);
                 CREATE TABLE app.t (k int CONSTRAINT t_check CHECK (g(k) > 0), d int DEFAULT g(1), e int GENERATED ALWAYS AS (g(k)) STORED,
                                     CONSTRAINT t_ex EXCLUDE USING btree (g(k) WITH =));
                 CREATE INDEX t_expr ON app.t (g(k)); CREATE STATISTICS app.st ON g(k), (k + 1) FROM app.t;
                 CREATE TRIGGER tr BEFORE INSERT ON app.t FOR EACH ROW WHEN (g(NEW.k) > 0) EXECUTE FUNCTION app.tf();
                 CREATE TABLE app.p (k int) PARTITION BY LIST (g(k)); CREATE TABLE app.p1 PARTITION OF app.p DEFAULT;
                 CREATE TABLE app.log (k int); CREATE RULE r AS ON UPDATE TO app.t WHERE g(NEW.k) > 5 DO ALSO DELETE FROM app.log;
                 ALTER EXTENSION hstore ADD FUNCTION {member}.g(int); SET search_path = {path};
                 DROP EXTENSION hstore CASCADE; SET search_path = public"
            ))
            .expect(member);
            for query in [
                "SELECT count(*) FROM pg_constraint WHERE conname = 't_check'",
                "SELECT count(*) FROM pg_constraint WHERE conname = 't_ex'",
                "SELECT count(*) FROM pg_constraint WHERE contypid <> 0 AND connamespace = 'app'::regnamespace",
                "SELECT count(*) FROM pg_class WHERE relname = 't_expr'",
                "SELECT count(*) FROM pg_class WHERE relname = 'p'",
                "SELECT count(*) FROM pg_attribute WHERE attrelid = 'app.t'::regclass AND attname = 'e'",
                "SELECT count(*) FROM pg_attrdef a JOIN pg_attribute t ON attrelid = adrelid AND attnum = adnum WHERE attname = 'd'",
                "SELECT count(*) FROM pg_type WHERE typname = 'dd'",
                "SELECT count(*) FROM pg_trigger WHERE tgname = 'tr'",
                "SELECT count(*) FROM pg_statistic_ext",
                "SELECT count(*) FROM pg_rewrite WHERE rulename = 'r'",
            ] {
                assert_eq!(rows(&mut c, query), [[left]], "{member}, path {path}: {query}");
            }
            c.batch_execute("INSERT INTO app.t (k) VALUES (1)").expect(member);
        }
    }
}

/// An overload that fits a stored call better does not take it over when it is added, but does
/// when the call is analyzed again for a column's new type.
#[test]
fn a_stored_call_keeps_its_overload_until_its_column_changes_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION g(bigint) RETURNS bigint LANGUAGE sql IMMUTABLE AS 'SELECT $1';
         CREATE TABLE t (k bigint CHECK (g(k) > 0), d int DEFAULT g(1)); CREATE TABLE u (LIKE t INCLUDING ALL); CREATE TABLE c () INHERITS (t);
         CREATE FUNCTION g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1'",
    )
    .expect("setup");
    let users = "SELECT refobjid::regprocedure::text, count(*) FROM pg_depend
         WHERE refclassid = 'pg_proc'::regclass AND classid IN ('pg_constraint'::regclass, 'pg_attrdef'::regclass)
         AND refobjid IN ('g(int)'::regprocedure, 'g(bigint)'::regprocedure) GROUP BY 1 ORDER BY 1";
    assert_eq!(rows(&mut c, users), [["g(bigint)", "6"]]);
    expect_code(c.batch_execute("DROP FUNCTION g(bigint)"), "2BP01");
    c.batch_execute("ALTER TABLE t ALTER COLUMN k TYPE int").expect("a new type");
    assert_eq!(rows(&mut c, users), [["g(bigint)", "4"], ["g(integer)", "2"]]);
}

#[test]
fn create_extension_needs_or_installs_what_it_requires() {
    let (_db, mut c) = setup();
    let e = expect_code(c.batch_execute("CREATE EXTENSION earthdistance"), "42704");
    assert_eq!(message(&e), "required extension \"cube\" is not installed");
    let hint = e.as_db_error().and_then(|d| d.hint());
    assert_eq!(hint, Some("Use CREATE EXTENSION ... CASCADE to install required extensions too."));
    c.batch_execute("CREATE SCHEMA e1; CREATE EXTENSION earthdistance SCHEMA e1 CASCADE").expect("with cascade");
    let installed = "SELECT extname, extnamespace::regnamespace::text FROM pg_extension WHERE extname <> 'plpgsql' ORDER BY 1";
    assert_eq!(rows(&mut c, installed), [["cube", "e1"], ["earthdistance", "e1"]]);
    let detail = "extension earthdistance depends on extension cube".to_owned();
    let drop_cube = "cannot drop extension cube because other objects depend on it".to_owned();
    assert_eq!(refused(&mut c, "DROP EXTENSION cube"), (drop_cube, detail));
    c.batch_execute("DROP EXTENSION cube, earthdistance").expect("both together");
    assert!(rows(&mut c, installed).is_empty());
    c.batch_execute("CREATE EXTENSION earthdistance CASCADE; DROP EXTENSION cube CASCADE").expect("the one that requires it goes too");
    assert!(rows(&mut c, installed).is_empty());
}

#[test]
fn drop_owned_keeps_the_members_of_others_extensions_and_drops_its_own() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE ROLE ext_role; CREATE EXTENSION hstore; CREATE TABLE t (a int); ALTER TABLE t OWNER TO ext_role;
         ALTER EXTENSION hstore ADD TABLE t; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1';
         ALTER FUNCTION f() OWNER TO ext_role",
    )
    .expect("setup");
    for drop in ["DROP OWNED BY ext_role", "DROP OWNED BY ext_role CASCADE"] {
        let e = expect_code(c.batch_execute(drop), "2BP01");
        assert_eq!(message(&e), "cannot drop table t because extension hstore requires it");
        assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("You can drop extension hstore instead."));
    }
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_proc WHERE proname = 'f'"), [["1"]]);
    c.batch_execute("DROP EXTENSION hstore; ALTER ROLE ext_role SUPERUSER; SET ROLE ext_role; CREATE EXTENSION citext; RESET ROLE")
        .expect("an extension of the role");
    let owner = "SELECT extowner::regrole::text FROM pg_extension WHERE extname = 'citext'";
    assert_eq!(rows(&mut c, owner), [["ext_role"]]);
    let e = expect_code(c.batch_execute("DROP ROLE ext_role"), "2BP01");
    let detail = e.as_db_error().and_then(|d| d.detail()).unwrap_or_default();
    assert!(detail.lines().any(|l| l == "owner of extension citext"), "{detail}");
    c.batch_execute("DROP OWNED BY ext_role; DROP ROLE ext_role").expect("nothing is left");
    assert!(rows(&mut c, owner).is_empty());
}
