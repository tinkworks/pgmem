//! Where an extension's objects live: `CREATE EXTENSION ... WITH SCHEMA`, `ALTER EXTENSION ...
//! SET SCHEMA`, the `pg_depend` rows (deptype `e`) that tie them to the extension, and how their
//! names print when their schema is not on the search path.

use crate::support::{expect_code, message, setup, texts};
use postgres::{Client, NoTls};

fn rows(c: &mut Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

fn one(c: &mut Client, sql: &str) -> String {
    rows(c, sql).remove(0).remove(0)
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
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA ext; CREATE EXTENSION citext WITH SCHEMA ext; CREATE TABLE users (id int, email ext.citext)")
        .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA ext"), "2BP01");
    assert_eq!(message(&e), "cannot drop schema ext because other objects depend on it");
    c.batch_execute("DROP SCHEMA ext CASCADE").expect("cascade");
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
