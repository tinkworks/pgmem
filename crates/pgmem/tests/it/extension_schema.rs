//! Where an extension's objects live: `CREATE EXTENSION ... WITH SCHEMA`, `ALTER EXTENSION ...
//! SET SCHEMA`, the `pg_depend` rows (deptype `e`) that tie them to the extension, and how their
//! names print when their schema is not on the search path.

use crate::support::{RawConn, expect_code, message, setup, texts};
use postgres::{Client, NoTls};

fn rows(c: &mut Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

fn one(c: &mut Client, sql: &str) -> String {
    rows(c, sql).remove(0).remove(0)
}

fn detail(e: &postgres::Error) -> String {
    e.as_db_error().and_then(|d| d.detail()).unwrap_or_default().to_owned()
}

/// The notice of a DROP that takes several `objects` along, with its DETAIL.
fn cascades(objects: &[&str]) -> String {
    let lines: Vec<String> = objects.iter().map(|o| format!("drop cascades to {o}")).collect();
    format!("drop cascades to {} other objects\n{}", objects.len(), lines.join("\n"))
}

/// Fails with `code` and `text`, and leaves nothing behind.
fn refused(c: &mut Client, sql: &str, code: &str, text: &str) {
    let e = expect_code(c.batch_execute(sql), code);
    assert_eq!(message(&e), text, "{sql}");
}

/// How many objects of `class` (a catalog name) the extension owns, by `pg_depend`.
fn members(c: &mut Client, ext: &str, class: &str) -> String {
    one(
        c,
        &format!(
            "SELECT count(*) FROM pg_depend WHERE deptype = 'e' AND classid = '{class}'::regclass AND refclassid = 'pg_extension'::regclass
               AND refobjid = (SELECT oid FROM pg_extension WHERE extname = '{ext}')"
        ),
    )
}

#[test]
fn with_schema_puts_the_types_and_functions_there() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext; CREATE EXTENSION pgcrypto WITH SCHEMA ext")
        .expect("setup");
    assert_eq!(one(&mut c, "SELECT extnamespace::regnamespace::text FROM pg_extension WHERE extname = 'citext'"), "ext");
    assert_eq!(
        rows(&mut c, "SELECT typname, typnamespace::regnamespace::text FROM pg_type WHERE typname IN ('citext', '_citext') ORDER BY 1"),
        [["_citext", "ext"], ["citext", "ext"]]
    );
    assert_eq!(
        rows(&mut c, "SELECT proname, pronamespace::regnamespace::text FROM pg_proc WHERE proname IN ('digest', 'gen_salt') ORDER BY 1, 2")
            .into_iter()
            .map(|r| r[1].clone())
            .collect::<Vec<_>>(),
        ["ext"; 4]
    );
    // The type is found by its qualified name, and no longer in public.
    assert_eq!(one(&mut c, "SELECT pg_typeof('Ab'::ext.citext)::text"), "ext.citext");
    assert_eq!(one(&mut c, "SELECT 'ext.citext'::regtype::text"), "ext.citext");
    let e = expect_code(c.batch_execute("SELECT 'a'::public.citext"), "42704");
    assert_eq!(message(&e), "type \"public.citext\" does not exist");
    assert_eq!(one(&mut c, "SELECT encode(ext.digest('x', 'sha256'), 'hex') = encode(ext.digest('x', 'sha256'), 'hex')"), "t");
    let e = expect_code(c.batch_execute("SELECT public.digest('x', 'sha256')"), "42883");
    assert_eq!(message(&e), "function public.digest(unknown, unknown) does not exist");
    // Neither is on the search path, so the type's name carries its schema; with ext on the
    // path it is bare.
    c.batch_execute("CREATE TABLE users (email ext.citext)").expect("table");
    let typ = "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'users'::regclass AND attname = 'email'";
    assert_eq!(one(&mut c, typ), "ext.citext");
    assert_eq!(one(&mut c, "SELECT pg_typeof(email)::text FROM (SELECT 'a'::ext.citext AS email) s"), "ext.citext");
    c.batch_execute("SET search_path = ext, public").expect("path");
    assert_eq!(one(&mut c, typ), "citext");
    assert_eq!(one(&mut c, "SELECT pg_typeof(email)::text FROM users UNION ALL SELECT 'citext' LIMIT 1"), "citext");
}

#[test]
fn members_are_tied_to_the_extension_in_pg_depend() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext; CREATE EXTENSION pgcrypto; CREATE EXTENSION \"uuid-ossp\"",
    )
    .expect("setup");
    assert_eq!(members(&mut c, "pgcrypto", "pg_proc"), "37");
    assert_eq!(members(&mut c, "uuid-ossp", "pg_proc"), "10");
    assert_eq!(members(&mut c, "citext", "pg_type"), "2");
    // Every function the extension created is listed in pg_proc and ordinary views see it.
    assert_eq!(
        rows(
            &mut c,
            "SELECT p.proname FROM pg_depend d JOIN pg_proc p ON p.oid = d.objid
             WHERE d.deptype = 'e' AND d.classid = 'pg_proc'::regclass AND p.proname IN ('digest', 'hmac', 'crypt', 'gen_salt', 'uuid_nil')
             GROUP BY 1 ORDER BY 1"
        ),
        [["crypt"], ["digest"], ["gen_salt"], ["hmac"], ["uuid_nil"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT pg_describe_object(classid, objid, objsubid) FROM pg_depend
             WHERE deptype = 'e' AND classid = 'pg_type'::regclass ORDER BY 1"
        ),
        [["type ext.citext"], ["type ext.citext[]"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT pg_describe_object(classid, objid, objsubid) FROM pg_depend
             WHERE deptype = 'e' AND classid = 'pg_proc'::regclass AND objid = 'public.gen_salt(text)'::regprocedure"
        ),
        [["function gen_salt(text)"]]
    );
    // What the extension does not own has no such row.
    c.batch_execute("CREATE FUNCTION mine() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE TABLE t (a int)").expect("user objects");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_depend WHERE deptype = 'e' AND objid IN ('mine'::regproc, 't'::regclass)"), "0");
    // ALTER EXTENSION ... ADD attaches an object, DROP detaches it.
    c.batch_execute("ALTER EXTENSION pgcrypto ADD TABLE t; ALTER EXTENSION pgcrypto ADD FUNCTION mine()").expect("add");
    assert_eq!(
        rows(
            &mut c,
            "SELECT classid::regclass::text, refobjid = (SELECT oid FROM pg_extension WHERE extname = 'pgcrypto') FROM pg_depend
             WHERE deptype = 'e' AND objid IN ('mine'::regproc, 't'::regclass) ORDER BY 1"
        ),
        [["pg_class", "t"], ["pg_proc", "t"]]
    );
    c.batch_execute("ALTER EXTENSION pgcrypto DROP TABLE t").expect("drop");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_depend WHERE deptype = 'e' AND objid = 't'::regclass"), "0");
    // Dropping the extension takes the rows with it.
    c.batch_execute("ALTER EXTENSION pgcrypto DROP FUNCTION mine(); DROP EXTENSION pgcrypto").expect("drop extension");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_proc WHERE proname = 'digest'"), "0");
    assert_eq!(
        one(&mut c, "SELECT count(*) FROM pg_depend WHERE deptype = 'e' AND classid = 'pg_proc'::regclass AND objid = 'mine'::regproc"),
        "0"
    );
}

#[test]
fn names_carry_the_schema_when_it_is_not_on_the_search_path() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext; CREATE EXTENSION pgcrypto;
         CREATE TABLE public.users (email citext, token bytea DEFAULT digest('x', 'sha256'))",
    )
    .expect("setup");
    let default = "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'public.users'::regclass";
    let typ = "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'public.users'::regclass AND attname = 'email'";
    assert_eq!(one(&mut c, default), "digest('x'::text, 'sha256'::text)");
    assert_eq!(one(&mut c, typ), "citext");
    c.batch_execute("SET search_path = pg_catalog").expect("path");
    assert_eq!(one(&mut c, default), "public.digest('x'::text, 'sha256'::text)");
    assert_eq!(one(&mut c, typ), "public.citext");
    assert_eq!(one(&mut c, "SELECT 'a'::public.citext::text"), "a");
    assert_eq!(one(&mut c, "SELECT encode(public.digest('x', 'sha256'), 'hex') LIKE '2d71%'"), "t");
    // The array type, and the extension's own types in error messages.
    assert_eq!(one(&mut c, "SELECT format_type('public.citext[]'::regtype, NULL)"), "public.citext[]");
    c.batch_execute("SET search_path = public").expect("path");
    assert_eq!(one(&mut c, typ), "citext");
    // pg_catalog's own functions never carry a schema.
    c.batch_execute("SET search_path = pg_catalog; CREATE TABLE public.d (a text DEFAULT lower('X'))").expect("table");
    assert_eq!(one(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'public.d'::regclass"), "lower('X'::text)");
}

#[test]
fn set_schema_moves_the_types_and_functions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext; CREATE EXTENSION pgcrypto; CREATE SCHEMA s1;
         CREATE TABLE public.users (email citext, token bytea DEFAULT digest('x', 'sha256'));
         INSERT INTO public.users VALUES ('Ann@Example.com')",
    )
    .expect("setup");
    c.batch_execute("ALTER EXTENSION citext SET SCHEMA s1; ALTER EXTENSION pgcrypto SET SCHEMA s1").expect("move");
    assert_eq!(one(&mut c, "SELECT typnamespace::regnamespace::text FROM pg_type WHERE typname = 'citext'"), "s1");
    assert_eq!(one(&mut c, "SELECT DISTINCT pronamespace::regnamespace::text FROM pg_proc WHERE proname = 'digest'"), "s1");
    // The existing column keeps its type, now named by its new schema.
    assert_eq!(
        one(
            &mut c,
            "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'public.users'::regclass AND attname = 'email'"
        ),
        "s1.citext"
    );
    assert_eq!(one(&mut c, "SELECT count(*) FROM public.users WHERE email OPERATOR(s1.=) 'ann@example.com'::s1.citext"), "1");
    assert_eq!(
        one(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'public.users'::regclass"),
        "s1.digest('x'::text, 'sha256'::text)"
    );
    let e = expect_code(c.batch_execute("SELECT 'a'::public.citext"), "42704");
    assert_eq!(message(&e), "type \"public.citext\" does not exist");
    assert_eq!(one(&mut c, "SELECT pg_typeof('a'::s1.citext)::text"), "s1.citext");
    assert_eq!(one(&mut c, "SELECT encode(s1.digest('x', 'sha256'), 'hex') LIKE '2d71%'"), "t");
    // Back to a schema on the search path.
    c.batch_execute("ALTER EXTENSION citext SET SCHEMA public; ALTER EXTENSION pgcrypto SET SCHEMA public").expect("move back");
    assert_eq!(
        one(
            &mut c,
            "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'public.users'::regclass AND attname = 'email'"
        ),
        "citext"
    );
    assert_eq!(members(&mut c, "citext", "pg_type"), "2");
}

#[test]
fn drop_extension_with_a_column_and_index_using_a_member() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext; CREATE TABLE users (id int, email ext.citext); CREATE INDEX users_email ON users (email)")
        .expect("setup");
    let e = expect_code(c.batch_execute("DROP EXTENSION citext"), "2BP01");
    assert_eq!(message(&e), "cannot drop extension citext because other objects depend on it");
    assert!(
        e.as_db_error().and_then(|d| d.detail()).is_some_and(|d| d.contains("column email of table users depends on type ext.citext")),
        "{:?}",
        e.as_db_error().and_then(|d| d.detail())
    );
    // Nothing was dropped.
    assert_eq!(members(&mut c, "citext", "pg_type"), "2");
    c.batch_execute("DROP EXTENSION citext CASCADE").expect("cascade");
    assert_eq!(
        rows(&mut c, "SELECT attname FROM pg_attribute WHERE attrelid = 'users'::regclass AND attnum > 0 AND NOT attisdropped"),
        [["id"]]
    );
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_indexes WHERE tablename = 'users'"), "0");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_type WHERE typname = 'citext'"), "0");
    let e = expect_code(c.batch_execute("SELECT 'a'::ext.citext"), "42704");
    assert_eq!(message(&e), "type \"ext.citext\" does not exist");
    // Without a user of the type, the extension just goes.
    c.batch_execute("CREATE EXTENSION citext WITH SCHEMA ext; DROP EXTENSION citext").expect("recreate and drop");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_extension WHERE extname = 'citext'"), "0");
}

fn dbname(conninfo: &str, name: &str) -> String {
    let mut parts: Vec<String> = conninfo.split_whitespace().filter(|p| !p.starts_with("dbname=")).map(str::to_owned).collect();
    parts.push(format!("dbname={name}"));
    parts.join(" ")
}

#[test]
fn each_database_has_its_own_extension_schema() {
    let (db, mut c) = setup();
    let other = format!("ext_other_{}", std::process::id());
    c.batch_execute(&format!("CREATE DATABASE {other}")).expect("database");
    let mut d2 = Client::connect(&dbname(db.conninfo(), &other), NoTls).expect("connect");
    c.batch_execute("CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext").expect("first database");
    d2.batch_execute("CREATE SCHEMA ext; CREATE SCHEMA other; CREATE EXTENSION citext WITH SCHEMA other").expect("second database");
    assert_eq!(one(&mut c, "SELECT pg_typeof('a'::ext.citext)::text"), "ext.citext");
    assert_eq!(one(&mut d2, "SELECT pg_typeof('a'::other.citext)::text"), "other.citext");
    let e = expect_code(d2.batch_execute("SELECT 'a'::ext.citext"), "42704");
    assert_eq!(message(&e), "type \"ext.citext\" does not exist");
    let e = expect_code(c.batch_execute("SELECT 'a'::other.citext"), "3F000");
    assert_eq!(message(&e), "schema \"other\" does not exist");
    assert_eq!(one(&mut c, "SELECT extnamespace::regnamespace::text FROM pg_extension WHERE extname = 'citext'"), "ext");
    assert_eq!(one(&mut d2, "SELECT extnamespace::regnamespace::text FROM pg_extension WHERE extname = 'citext'"), "other");
    drop(d2);
    c.batch_execute(&format!("DROP DATABASE {other} WITH (FORCE)")).expect("drop database");
}

#[test]
fn renaming_the_schema_takes_the_extension_along() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext; CREATE EXTENSION pgcrypto WITH SCHEMA ext;
         CREATE TABLE users (email ext.citext, token bytea DEFAULT ext.digest('x', 'sha256'))",
    )
    .expect("setup");
    c.batch_execute("ALTER SCHEMA ext RENAME TO extn").expect("rename");
    assert_eq!(one(&mut c, "SELECT extnamespace::regnamespace::text FROM pg_extension WHERE extname = 'citext'"), "extn");
    assert_eq!(one(&mut c, "SELECT typnamespace::regnamespace::text FROM pg_type WHERE typname = 'citext'"), "extn");
    assert_eq!(
        one(&mut c, "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'users'::regclass AND attname = 'email'"),
        "extn.citext"
    );
    assert_eq!(one(&mut c, "SELECT pg_typeof('a'::extn.citext)::text"), "extn.citext");
    assert_eq!(one(&mut c, "SELECT encode(extn.digest('x', 'sha256'), 'hex') LIKE '2d71%'"), "t");
    let e = expect_code(c.batch_execute("SELECT 'a'::ext.citext"), "3F000");
    assert_eq!(message(&e), "schema \"ext\" does not exist");
}

#[test]
fn dropping_the_schema_cascades_to_the_extension() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext; CREATE TABLE users (id int, email ext.citext)")
        .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA ext"), "2BP01");
    assert_eq!(message(&e), "cannot drop schema ext because other objects depend on it");
    assert_eq!(detail(&e), "extension citext depends on schema ext\ncolumn email of table users depends on type ext.citext");
    let notices = RawConn::connect(&db, &mut c).query("DROP SCHEMA ext CASCADE").notices;
    assert_eq!(notices, [cascades(&["extension citext", "column email of table users"])]);
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_extension WHERE extname = 'citext'"), "0");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_type WHERE typname = 'citext'"), "0");
    assert_eq!(
        one(&mut c, "SELECT count(*) FROM pg_attribute WHERE attrelid = 'users'::regclass AND attnum > 0 AND NOT attisdropped"),
        "1"
    );
}

#[test]
fn implemented_extension_functions_resolve_by_the_extensions_schema() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE EXTENSION pgcrypto").expect("setup");
    assert_eq!(one(&mut c, "SELECT length(public.gen_random_uuid()::text)"), "36");
    assert_eq!(one(&mut c, "SELECT length(pg_catalog.gen_random_uuid()::text)"), "36");
    c.batch_execute("CREATE SCHEMA s2; ALTER EXTENSION pgcrypto SET SCHEMA s2").expect("move");
    assert_eq!(one(&mut c, "SELECT length(s2.gen_random_uuid()::text)"), "36");
    expect_code(c.batch_execute("SELECT public.gen_random_uuid()"), "42883");
}

#[test]
fn an_unqualified_name_finds_one_function_per_signature() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE EXTENSION pgcrypto").expect("setup");
    // pg_catalog has the same function, and comes first on the path.
    assert_eq!(
        rows(
            &mut c,
            "SELECT 'gen_random_uuid'::regproc::oid::text, 'gen_random_uuid()'::regprocedure::oid::text,
                    'gen_random_uuid'::regproc::text, 'public.gen_random_uuid'::regproc::text"
        ),
        [["3432", "3432", "gen_random_uuid", "public.gen_random_uuid"]]
    );
    assert_eq!(one(&mut c, "SELECT 'digest(text,text)'::regprocedure::text"), "digest(text,text)");
    refused(&mut c, "SELECT 'digest'::regproc", "42725", "more than one function named \"digest\"");
    c.batch_execute("SET search_path = public, pg_catalog").expect("path");
    assert_eq!(one(&mut c, "SELECT 'gen_random_uuid'::regproc::oid = 'public.gen_random_uuid'::regproc::oid"), "t");
}

const USERS_OF_CITEXT: &str = "CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext;
    CREATE TABLE users (id int, email ext.citext, tags ext.citext[]);
    CREATE VIEW v AS SELECT email FROM users; CREATE VIEW v2 AS SELECT id FROM users;
    CREATE TABLE ext.local (a ext.citext); CREATE TABLE ext.plain (a int);
    CREATE TABLE d (a text DEFAULT 'x'::ext.citext, b int)";

#[test]
fn drop_schema_reports_what_goes_with_its_extension() {
    let (db, mut c) = setup();
    c.batch_execute(USERS_OF_CITEXT).expect("setup");
    let lines = "extension citext depends on schema ext
column tags of table users depends on type ext.citext[]
column email of table users depends on type ext.citext
view v depends on column email of table users
default value for column a of table d depends on type ext.citext
table ext.local depends on schema ext
table ext.plain depends on schema ext";
    let e = expect_code(c.batch_execute("DROP SCHEMA ext"), "2BP01");
    assert_eq!(detail(&e), lines);
    let gone = [
        "extension citext",
        "column tags of table users",
        "column email of table users",
        "view v",
        "default value for column a of table d",
        "table ext.local",
        "table ext.plain",
    ];
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(raw.query("BEGIN; DROP SCHEMA ext CASCADE; ROLLBACK").notices, [cascades(&gone)]);
    // DROP OWNED drops the schema the same way.
    let role = format!("ext_owner_{}", std::process::id());
    c.batch_execute(&format!("CREATE ROLE {role}; ALTER SCHEMA ext OWNER TO {role}")).expect("role");
    let e = expect_code(c.batch_execute(&format!("DROP OWNED BY {role}")), "2BP01");
    assert_eq!(detail(&e), lines);
    assert_eq!(raw.query(&format!("DROP OWNED BY {role} CASCADE")).notices, [cascades(&gone)]);
    c.batch_execute(&format!("DROP ROLE {role}")).expect("drop role");
    assert_eq!(rows(&mut c, "SELECT * FROM v2"), Vec::<Vec<String>>::new());
    refused(&mut c, "SELECT * FROM v", "42P01", "relation \"v\" does not exist");
    c.batch_execute("INSERT INTO d DEFAULT VALUES").expect("the default is gone");
}

#[test]
fn drop_extension_takes_everything_that_uses_its_types() {
    let (db, mut c) = setup();
    c.batch_execute(USERS_OF_CITEXT).expect("setup");
    let e = expect_code(c.batch_execute("DROP EXTENSION citext"), "2BP01");
    assert_eq!(
        detail(&e),
        "column tags of table users depends on type ext.citext[]
column email of table users depends on type ext.citext
view v depends on column email of table users
column a of table ext.local depends on type ext.citext
default value for column a of table d depends on type ext.citext"
    );
    let notices = RawConn::connect(&db, &mut c).query("DROP EXTENSION citext CASCADE").notices;
    let gone = [
        "column tags of table users",
        "column email of table users",
        "view v",
        "column a of table ext.local",
        "default value for column a of table d",
    ];
    assert_eq!(notices, [cascades(&gone)]);
    refused(&mut c, "SELECT * FROM v", "42P01", "relation \"v\" does not exist");
    c.batch_execute("INSERT INTO d DEFAULT VALUES; SELECT * FROM v2").expect("the rest stays");
    // A name without a schema depends on the type as well.
    c.batch_execute("CREATE EXTENSION citext; CREATE VIEW cast_only AS SELECT 'x'::citext AS c").expect("again");
    let e = expect_code(c.batch_execute("DROP EXTENSION citext"), "2BP01");
    assert_eq!(detail(&e), "view cast_only depends on type citext");
    c.batch_execute("CREATE DOMAIN tag AS citext; DROP EXTENSION citext CASCADE").expect("cascade");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_type WHERE typname IN ('tag', 'cast_only')"), "0");
}

#[test]
fn an_extension_does_not_install_over_existing_names() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE FUNCTION digest(text, text) RETURNS int LANGUAGE sql AS 'SELECT 1'").expect("function");
    refused(&mut c, "CREATE EXTENSION pgcrypto", "42723", "function \"digest\" already exists with same argument types");
    c.batch_execute("DROP FUNCTION digest(text, text); CREATE EXTENSION pgcrypto").expect("free again");
    for (create, drop) in [
        ("CREATE TABLE citext (a int)", "DROP TABLE citext"),
        ("CREATE VIEW citext AS SELECT 1 AS a", "DROP VIEW citext"),
        ("CREATE TYPE citext AS (a int)", "DROP TYPE citext"),
    ] {
        c.batch_execute(create).expect(create);
        refused(&mut c, "CREATE EXTENSION citext", "42710", "type \"citext\" already exists");
        c.batch_execute(drop).expect(drop);
    }
    // The array type takes another name.
    c.batch_execute("CREATE TYPE _citext AS (a int); CREATE EXTENSION citext").expect("array name taken");
    assert_eq!(one(&mut c, "SELECT ('{Ab}'::citext[])[1] = 'aB'"), "t");
    c.batch_execute("DROP EXTENSION citext; DROP TYPE _citext; CREATE EXTENSION citext").expect("again");
    // Nor does it move over them.
    c.batch_execute(
        "CREATE SCHEMA o; CREATE TABLE o.citext (a int); CREATE FUNCTION o.digest(text, text) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    )
    .expect("other schema");
    refused(&mut c, "ALTER EXTENSION citext SET SCHEMA o", "42710", "type \"citext\" already exists in schema \"o\"");
    c.batch_execute("DROP TABLE o.citext; CREATE TYPE o._citext AS (a int)").expect("array name");
    refused(&mut c, "ALTER EXTENSION citext SET SCHEMA o", "42710", "type \"_citext\" already exists in schema \"o\"");
    refused(&mut c, "ALTER EXTENSION pgcrypto SET SCHEMA o", "42723", "function digest(text, text) already exists in schema \"o\"");
    c.batch_execute("DROP TYPE o._citext; DROP FUNCTION o.digest(text, text); ALTER EXTENSION citext SET SCHEMA o; ALTER EXTENSION pgcrypto SET SCHEMA o")
        .expect("both move");
}

#[test]
fn nothing_takes_a_name_an_extension_has() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext; CREATE EXTENSION pgcrypto; CREATE SCHEMA o; CREATE TABLE o.citext (a int);
         CREATE TABLE t (a int); CREATE VIEW v AS SELECT 1 AS a; CREATE MATERIALIZED VIEW m AS SELECT 1 AS a; CREATE TYPE ty AS (a int);
         CREATE FUNCTION f(text, text) RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION o.digest(text, text) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    )
    .expect("setup");
    for sql in [
        "CREATE TABLE citext (a int)",
        "CREATE TABLE IF NOT EXISTS citext (a int)",
        "CREATE TABLE citext AS SELECT 1 AS a",
        "CREATE VIEW citext AS SELECT 1 AS a",
        "CREATE MATERIALIZED VIEW citext AS SELECT 1 AS a",
        "CREATE TYPE citext AS (a int)",
        "CREATE TYPE citext AS ENUM ('a')",
        "CREATE TYPE citext AS RANGE (subtype = int4)",
        "CREATE DOMAIN citext AS int",
        "ALTER TABLE t RENAME TO citext",
        "ALTER VIEW v RENAME TO citext",
        "ALTER MATERIALIZED VIEW m RENAME TO citext",
        "ALTER TYPE ty RENAME TO citext",
    ] {
        refused(&mut c, sql, "42710", "type \"citext\" already exists");
    }
    refused(&mut c, "ALTER TABLE o.citext SET SCHEMA public", "42710", "type \"citext\" already exists in schema \"public\"");
    let exists = "function \"digest\" already exists with same argument types";
    refused(&mut c, "CREATE FUNCTION digest(text, text) RETURNS bytea LANGUAGE sql AS 'SELECT NULL::bytea'", "42723", exists);
    refused(
        &mut c,
        "CREATE AGGREGATE gen_salt(text) (sfunc = textcat, stype = text)",
        "42723",
        "function \"gen_salt\" already exists with same argument types",
    );
    let taken = "function digest(text, text) already exists in schema \"public\"";
    refused(&mut c, "ALTER FUNCTION f(text, text) RENAME TO digest", "42723", taken);
    refused(&mut c, "ALTER FUNCTION o.digest(text, text) SET SCHEMA public", "42723", taken);
    // Other arguments, and the array type's name, are free.
    c.batch_execute("CREATE FUNCTION digest(int) RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE TABLE _citext (a int)").expect("free");
    assert_eq!(one(&mut c, "SELECT ('{Ab}'::citext[])[1] = 'aB'"), "t");
}

#[test]
fn a_redefined_function_stays_the_extensions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE EXTENSION pgcrypto").expect("setup");
    let oid = one(&mut c, "SELECT 'gen_salt(text)'::regprocedure::oid::text");
    refused(
        &mut c,
        "CREATE OR REPLACE FUNCTION gen_salt(text) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "42P13",
        "cannot change return type of existing function",
    );
    c.batch_execute("CREATE OR REPLACE FUNCTION gen_salt(text) RETURNS text LANGUAGE sql AS $$ SELECT 'mine ' || $1 $$").expect("replace");
    assert_eq!(rows(&mut c, "SELECT gen_salt('a'), public.gen_salt('b')"), [["mine a", "mine b"]]);
    assert_eq!(rows(&mut c, "SELECT oid::text FROM pg_proc WHERE proname = 'gen_salt' AND pronargs = 1"), [[oid]]);
    assert_eq!(members(&mut c, "pgcrypto", "pg_proc"), "37");
    refused(&mut c, "DROP FUNCTION gen_salt(text)", "2BP01", "cannot drop function gen_salt(text) because extension pgcrypto requires it");
    c.batch_execute("CREATE SCHEMA o; ALTER EXTENSION pgcrypto SET SCHEMA o").expect("move");
    assert_eq!(one(&mut c, "SELECT o.gen_salt('c')"), "mine c");
    c.batch_execute("DROP EXTENSION pgcrypto").expect("drop");
    assert_eq!(one(&mut c, "SELECT count(*) FROM pg_proc WHERE proname = 'gen_salt'"), "0");
    c.batch_execute("CREATE EXTENSION pgcrypto").expect("install again");
}

#[test]
fn stored_expressions_follow_the_type_to_another_schema() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA ext; CREATE SCHEMA s1; CREATE EXTENSION citext WITH SCHEMA ext;
         CREATE TABLE t (a text DEFAULT 'x'::ext.citext, arr text DEFAULT ('{x}'::ext.citext[])::text);
         CREATE VIEW v AS SELECT 'x'::ext.citext AS c",
    )
    .expect("setup");
    c.batch_execute("ALTER EXTENSION citext SET SCHEMA s1; INSERT INTO t DEFAULT VALUES").expect("the defaults still work");
    assert_eq!(rows(&mut c, "SELECT * FROM t"), [["x", "{x}"]]);
    assert_eq!(one(&mut c, "SELECT c::text FROM v"), "x");
    assert_eq!(
        rows(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 't'::regclass ORDER BY adnum"),
        [["'x'::s1.citext"], ["('{x}'::s1.citext[])::text"]]
    );
}

/// What `DROP EXTENSION citext` without CASCADE lists.
fn drop_detail(c: &mut Client) -> String {
    let e = expect_code(c.batch_execute("DROP EXTENSION citext"), "2BP01");
    assert_eq!(message(&e), "cannot drop extension citext because other objects depend on it");
    detail(&e)
}

#[test]
fn a_table_works_after_the_type_its_check_and_index_cast_to_is_dropped() {
    let (_db, mut c) = setup();
    let table = "CREATE TABLE users (id int, email text)";
    for part in ["ALTER TABLE users ADD CHECK (email::citext <> 'root')", "CREATE UNIQUE INDEX ON users ((email::citext))"] {
        c.batch_execute(&format!("CREATE EXTENSION citext; DROP TABLE IF EXISTS users; {table}; {part}")).expect("setup");
        drop_detail(&mut c);
        c.batch_execute("DROP EXTENSION citext CASCADE; INSERT INTO users VALUES (1, 'root'), (2, 'ROOT'), (3, 'root')").expect(part);
    }
    c.batch_execute(
        "DROP TABLE users; CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext;
         CREATE TABLE users (id int, email text CONSTRAINT ck CHECK (email::ext.citext::text <> 'root'));
         CREATE UNIQUE INDEX ui ON users ((email::ext.citext::text))",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA ext"), "2BP01");
    assert_eq!(
        detail(&e),
        "extension citext depends on schema ext\nconstraint ck on table users depends on type ext.citext\n\
         index ui depends on type ext.citext"
    );
    c.batch_execute("DROP SCHEMA ext CASCADE; INSERT INTO users VALUES (1, 'root'), (2, 'root')").expect("insert");
}

#[test]
fn drop_extension_takes_every_expression_that_names_its_type() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext; CREATE SCHEMA o;
         CREATE DOMAIN d AS text CONSTRAINT dc CHECK (VALUE::citext::text <> 'x');
         CREATE DOMAIN dd AS text DEFAULT 'x'::citext;
         CREATE TABLE users (id int, email text, c citext,
             g text GENERATED ALWAYS AS (email::citext::text) STORED,
             CONSTRAINT ck CHECK (email::citext::text <> 'root'),
             CONSTRAINT arr CHECK (email::citext[] IS NOT NULL),
             CONSTRAINT with_c CHECK (c IS NOT NULL OR email::citext IS NOT NULL),
             CONSTRAINT with_g CHECK (g::citext::text <> 'x'),
             CONSTRAINT ex EXCLUDE USING btree (id WITH =) WHERE (email::citext::text = 'x'));
         CREATE INDEX ie ON users ((email::citext::text));
         CREATE INDEX ip ON users (id) WHERE email::citext::text = 'a';
         CREATE STATISTICS o.st ON (email::citext::text), id FROM users;
         CREATE POLICY p ON users USING (c IS NOT NULL AND email::citext::text = 'a');
         CREATE VIEW vg AS SELECT g FROM users;
         CREATE TABLE parent (a text CONSTRAINT pc CHECK (a::citext::text <> 'x'));
         CREATE TABLE kid () INHERITS (parent);
         CREATE TABLE part (k int, a text CONSTRAINT tc CHECK (a::citext::text <> 'x')) PARTITION BY LIST (k);
         CREATE TABLE part1 PARTITION OF part DEFAULT;
         CREATE INDEX pi ON part ((a::citext::text));
         CREATE TABLE key (a citext, b text) PARTITION BY LIST ((b::citext::text));
         CREATE TABLE key1 PARTITION OF key DEFAULT",
    )
    .expect("setup");
    let objects = [
        ("constraint arr on table users", "type citext[]"),
        ("constraint dc", "type citext"),
        ("type dd", "type citext"),
        ("column c of table users", "type citext"),
        ("column g of table users", "type citext"),
        ("view vg", "column g of table users"),
        ("constraint ck on table users", "type citext"),
        ("constraint ex on table users", "type citext"),
        ("index ie", "type citext"),
        ("index ip", "type citext"),
        ("statistics object o.st", "type citext"),
        ("policy p on table users", "type citext"),
        ("constraint pc on table parent", "type citext"),
        ("constraint pc on table kid", "type citext"),
        ("constraint tc on table part", "type citext"),
        ("constraint tc on table part1", "type citext"),
        ("index pi", "type citext"),
        ("table key", "type citext"),
    ];
    let lines: Vec<String> = objects.iter().map(|(o, on)| format!("{o} depends on {on}")).collect();
    assert_eq!(drop_detail(&mut c), lines.join("\n"));

    let names: Vec<&str> = objects.iter().map(|(o, _)| *o).collect();
    assert_eq!(RawConn::connect(&db, &mut c).query("DROP EXTENSION citext CASCADE").notices, [cascades(&names)]);
    c.batch_execute(
        "INSERT INTO users VALUES (1, 'root'), (1, 'root'); INSERT INTO parent VALUES ('x'); INSERT INTO kid VALUES ('x');
         INSERT INTO part VALUES (1, 'x'); CREATE TABLE uses (d d); INSERT INTO uses VALUES ('x')",
    )
    .expect("everything left still works");
    assert_eq!(
        rows(
            &mut c,
            "SELECT attname::text FROM pg_attribute WHERE attrelid = 'users'::regclass AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
        ),
        [["id"], ["email"]]
    );
    assert_eq!(
        one(&mut c, "SELECT count(*) FROM pg_constraint WHERE conname IN ('ck', 'arr', 'with_c', 'with_g', 'ex', 'pc', 'tc', 'dc')"),
        "0"
    );
}

#[test]
fn drop_extension_takes_the_functions_that_use_its_type() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext;
         CREATE FUNCTION with_default(a text DEFAULT 'a'::citext::text) RETURNS text LANGUAGE sql AS 'SELECT a';
         CREATE FUNCTION with_body(a text) RETURNS text LANGUAGE sql BEGIN ATOMIC SELECT a::citext::text; END;
         CREATE FUNCTION takes(citext) RETURNS text LANGUAGE sql AS 'SELECT 1::text';
         CREATE FUNCTION takes(citext[]) RETURNS text LANGUAGE sql AS 'SELECT 1::text';
         CREATE FUNCTION gives() RETURNS citext LANGUAGE sql AS $$ SELECT 'a'::text::public.citext $$;
         CREATE FUNCTION other(text) RETURNS text LANGUAGE sql AS 'SELECT $1';
         CREATE TABLE t (a text DEFAULT with_default('q'))",
    )
    .expect("setup");
    let objects = [
        ("function takes(citext[])", "type citext[]"),
        ("function with_default(text)", "type citext"),
        ("default value for column a of table t", "function with_default(text)"),
        ("function with_body(text)", "type citext"),
        ("function takes(citext)", "type citext"),
        ("function gives()", "type citext"),
    ];
    let lines: Vec<String> = objects.iter().map(|(o, on)| format!("{o} depends on {on}")).collect();
    assert_eq!(drop_detail(&mut c), lines.join("\n"));
    let names: Vec<&str> = objects.iter().map(|(o, _)| *o).collect();
    assert_eq!(RawConn::connect(&db, &mut c).query("DROP EXTENSION citext CASCADE").notices, [cascades(&names)]);
    c.batch_execute("INSERT INTO t DEFAULT VALUES").expect("the default is gone");
    assert_eq!(rows(&mut c, "SELECT a IS NULL, other('b') FROM t"), [["t", "b"]]);
    expect_code(c.batch_execute("SELECT with_default()"), "42883");
}

#[test]
fn a_table_works_after_a_function_that_uses_the_type_is_dropped() {
    let (_db, mut c) = setup();
    let uses = [
        "ALTER TABLE users ADD CHECK (norm(email) <> 'root')",
        "CREATE UNIQUE INDEX ON users (norm(email))",
        "ALTER TABLE users ADD g text GENERATED ALWAYS AS (norm(email)::text) STORED",
        "ALTER TABLE users ALTER email SET DEFAULT norm('x')",
        // Through a function that does not use the type itself.
        "CREATE FUNCTION over(a text) RETURNS text LANGUAGE sql IMMUTABLE RETURN norm(a)::text; ALTER TABLE users ADD CHECK (over(email) <> 'root')",
    ];
    for part in uses {
        c.batch_execute(&format!(
            "CREATE EXTENSION citext;
             CREATE FUNCTION norm(text) RETURNS citext LANGUAGE sql IMMUTABLE AS 'SELECT lower($1)::public.citext';
             DROP TABLE IF EXISTS users; CREATE TABLE users (id int, email text); {part}"
        ))
        .expect("setup");
        drop_detail(&mut c);
        c.batch_execute(
            "DROP EXTENSION citext CASCADE; INSERT INTO users VALUES (1, 'root'), (2, 'ROOT'); INSERT INTO users (id) VALUES (3)",
        )
        .expect(part);
    }
}

#[test]
fn drop_extension_takes_what_calls_a_function_that_uses_its_type() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext;
         CREATE FUNCTION norm(text) RETURNS citext LANGUAGE sql IMMUTABLE AS 'SELECT lower($1)::public.citext';
         CREATE FUNCTION norm(int) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT $1::text';
         CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE FUNCTION over(a text) RETURNS text LANGUAGE sql IMMUTABLE BEGIN ATOMIC SELECT norm(a)::text; END;
         CREATE DOMAIN dc AS text CONSTRAINT dck CHECK (norm(VALUE) IS NOT NULL);
         CREATE DOMAIN dd AS text DEFAULT norm('q') CHECK (norm(VALUE) IS NOT NULL);
         CREATE TABLE users (id int, email text, c citext, dflt text DEFAULT norm('d'),
             g text GENERATED ALWAYS AS (norm(email)::text) STORED,
             CONSTRAINT ck CHECK (norm(email) IS NOT NULL),
             CONSTRAINT with_c CHECK (norm(c::text) IS NOT NULL),
             CONSTRAINT with_g CHECK (norm(g) IS NOT NULL),
             CONSTRAINT nest CHECK (over(email) IS NOT NULL),
             CONSTRAINT keep CHECK (norm(id) IS NOT NULL),
             CONSTRAINT ex EXCLUDE USING btree (id WITH =) WHERE (norm(email) IS NOT NULL));
         CREATE UNIQUE INDEX ie ON users ((norm(email)::text));
         CREATE INDEX ip ON users (id) WHERE norm(email) IS NOT NULL;
         CREATE STATISTICS st ON (norm(email)::text), id FROM users;
         CREATE POLICY p ON users USING (norm(email) IS NOT NULL);
         CREATE TRIGGER tw BEFORE INSERT ON users FOR EACH ROW WHEN (norm(NEW.email) IS NOT NULL) EXECUTE FUNCTION trg();
         CREATE VIEW v AS SELECT norm(email)::text AS n FROM users;
         CREATE VIEW v2 AS SELECT n FROM v;
         CREATE VIEW vg AS SELECT g FROM users;
         CREATE MATERIALIZED VIEW mv AS SELECT norm('m')::text AS n;
         CREATE TABLE part (k int, a text CONSTRAINT tc CHECK (norm(a) IS NOT NULL)) PARTITION BY LIST (k);
         CREATE TABLE part1 PARTITION OF part DEFAULT;
         CREATE INDEX pi ON part ((norm(a)::text));
         CREATE TABLE key (a text, b text) PARTITION BY LIST ((norm(b)::text));
         CREATE TABLE key1 PARTITION OF key DEFAULT",
    )
    .expect("setup");
    let norm = "function norm(text)";
    let objects = [
        (norm, "type citext"),
        ("function over(text)", norm),
        ("constraint nest on table users", "function over(text)"),
        ("constraint dck", norm),
        ("type dd", norm),
        ("default value for column dflt of table users", norm),
        ("column g of table users", norm),
        ("view vg", "column g of table users"),
        ("constraint ck on table users", norm),
        ("constraint ex on table users", norm),
        ("index ie", norm),
        ("index ip", norm),
        ("statistics object st", norm),
        ("policy p on table users", norm),
        ("trigger tw on table users", norm),
        ("view v", norm),
        ("view v2", "view v"),
        ("materialized view mv", norm),
        ("constraint tc on table part", norm),
        ("constraint tc on table part1", norm),
        ("index pi", norm),
        ("table key", norm),
        ("column c of table users", "type citext"),
    ];
    let lines: Vec<String> = objects.iter().map(|(o, on)| format!("{o} depends on {on}")).collect();
    assert_eq!(drop_detail(&mut c), lines.join("\n"));
    let names: Vec<&str> = objects.iter().map(|(o, _)| *o).collect();
    assert_eq!(RawConn::connect(&db, &mut c).query("DROP EXTENSION citext CASCADE").notices, [cascades(&names)]);
    c.batch_execute("INSERT INTO users VALUES (1, 'root'), (1, 'root'); INSERT INTO part VALUES (1, 'x')").expect("the tables still work");
    // A constraint that calls another function of the name stays.
    assert_eq!(rows(&mut c, "SELECT conname::text FROM pg_constraint WHERE conrelid = 'users'::regclass AND contype = 'c'"), [["keep"]]);
}

#[test]
fn a_schema_cascade_takes_what_calls_a_function_that_uses_its_extension() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext;
         CREATE FUNCTION norm(text) RETURNS ext.citext LANGUAGE sql IMMUTABLE AS 'SELECT lower($1)::ext.citext';
         CREATE TABLE users (id int, email text, CONSTRAINT ck CHECK (norm(email) IS NOT NULL));
         CREATE TABLE ext.inside (email text, CONSTRAINT ck2 CHECK (public.norm(email) IS NOT NULL));
         CREATE VIEW vo AS SELECT public.norm(email)::text AS n FROM ext.inside;
         CREATE INDEX ie ON users ((norm(email)::text))",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA ext"), "2BP01");
    assert_eq!(
        detail(&e),
        "extension citext depends on schema ext\nfunction norm(text) depends on type ext.citext\n\
         constraint ck on table users depends on function norm(text)\nindex ie depends on function norm(text)\n\
         table ext.inside depends on schema ext\nview vo depends on table ext.inside"
    );
    assert_eq!(
        RawConn::connect(&db, &mut c).query("DROP SCHEMA ext CASCADE").notices,
        [cascades(&["extension citext", "function norm(text)", "constraint ck on table users", "index ie", "table ext.inside", "view vo"])]
    );
    c.batch_execute("INSERT INTO users VALUES (1, 'a')").expect("insert");
}

#[test]
fn a_trigger_condition_that_casts_to_an_array_of_the_type_goes_with_it() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext; CREATE TYPE mood AS ENUM ('a');
         CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.id := 99; RETURN NEW; END';
         CREATE TABLE t (id int, tags text);
         CREATE TABLE p (id int, tags text) PARTITION BY LIST (id);
         CREATE TABLE p1 PARTITION OF p DEFAULT;
         CREATE TRIGGER tc BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.tags::citext[] IS NOT NULL) EXECUTE FUNCTION trg();
         CREATE TRIGGER tp BEFORE INSERT ON p FOR EACH ROW WHEN (NEW.tags::citext[] IS NOT NULL) EXECUTE FUNCTION trg();
         CREATE TRIGGER tm BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.tags::mood[] IS NOT NULL) EXECUTE FUNCTION trg()",
    )
    .expect("setup");
    assert_eq!(drop_detail(&mut c), "trigger tc on table t depends on type citext[]\ntrigger tp on table p depends on type citext[]");
    let e = expect_code(c.batch_execute("DROP TYPE mood"), "2BP01");
    assert_eq!(detail(&e), "trigger tm on table t depends on type mood[]");
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(raw.query("DROP EXTENSION citext CASCADE").notices, [cascades(&["trigger tc on table t", "trigger tp on table p"])]);
    assert_eq!(raw.query("DROP TYPE mood CASCADE").notices, ["drop cascades to trigger tm on table t"]);
    c.batch_execute("INSERT INTO t VALUES (1, '{a}'); INSERT INTO p VALUES (1, '{a}')").expect("insert");
    assert_eq!(rows(&mut c, "SELECT id::text FROM t UNION ALL SELECT id::text FROM p"), [["1"], ["1"]]);
}

#[test]
fn drop_extension_takes_the_functions_that_use_a_type_over_its_type() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext;
         CREATE DOMAIN addr AS citext; CREATE DOMAIN sub AS addr; CREATE DOMAIN other AS text;
         CREATE FUNCTION norm(text) RETURNS addr LANGUAGE sql IMMUTABLE AS 'SELECT lower($1)::public.addr';
         CREATE FUNCTION deep(text) RETURNS text LANGUAGE sql IMMUTABLE RETURN $1::sub::text;
         CREATE FUNCTION many(addr[]) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1';
         CREATE FUNCTION kept(text) RETURNS other LANGUAGE sql IMMUTABLE AS 'SELECT lower($1)::public.other';
         CREATE TABLE users (id int, email text, CONSTRAINT ck CHECK (norm(email) <> 'root'),
             CONSTRAINT keep CHECK (kept(email) <> 'x'));
         CREATE UNIQUE INDEX ui ON users (deep(email))",
    )
    .expect("setup");
    // What each is reported to depend on can differ: PostgreSQL may name one of citext's operators.
    let detail = drop_detail(&mut c);
    let mut objects: Vec<&str> = detail.lines().filter_map(|l| l.split(" depends on ").next()).collect();
    objects.sort_unstable();
    assert_eq!(
        objects,
        [
            "constraint ck on table users",
            "function deep(text)",
            "function many(addr[])",
            "function norm(text)",
            "index ui",
            "type addr",
            "type sub",
        ]
    );
    let notices = RawConn::connect(&db, &mut c).query("DROP EXTENSION citext CASCADE").notices;
    assert!(notices[0].starts_with("drop cascades to 7 other objects"), "{notices:?}");
    c.batch_execute("INSERT INTO users VALUES (1, 'root'), (1, 'root')").expect("the table still works");
    assert_eq!(rows(&mut c, "SELECT conname::text FROM pg_constraint WHERE conrelid = 'users'::regclass AND contype = 'c'"), [["keep"]]);
    assert_eq!(rows(&mut c, "SELECT proname::text FROM pg_proc WHERE proname IN ('norm', 'deep', 'many', 'kept')"), [["kept"]]);
}
