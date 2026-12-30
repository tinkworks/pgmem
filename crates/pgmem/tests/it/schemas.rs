//! Schemas: CREATE/ALTER/DROP SCHEMA, search_path resolution, qualified names, temporary
//! tables and how catalogs and deparsed definitions name objects in other schemas.

use crate::support::{RawConn, expect_code, message, setup, text_value, texts};

#[test]
fn search_path_resolves_and_chooses_the_creation_schema() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; CREATE TABLE app.items (id int, name text); INSERT INTO app.items VALUES (1, 'in app');
         CREATE TABLE public.items (id int, name text); INSERT INTO public.items VALUES (2, 'in public')",
    )
    .expect("setup");
    assert_eq!(text_value(&mut c, "SELECT name FROM items"), Some("in public".into()));
    assert_eq!(text_value(&mut c, "SELECT current_schema()"), Some("public".into()));
    c.batch_execute("SET search_path TO app, public").expect("set");
    assert_eq!(text_value(&mut c, "SELECT name FROM items"), Some("in app".into()));
    assert_eq!(text_value(&mut c, "SELECT current_schemas(true)::text"), Some("{pg_catalog,app,public}".into()));
    c.batch_execute("CREATE TABLE created_here (a int)").expect("create");
    assert_eq!(
        text_value(&mut c, "SELECT table_schema FROM information_schema.tables WHERE table_name = 'created_here'"),
        Some("app".into())
    );
    c.batch_execute("SET search_path TO nosuch").expect("set");
    let e = expect_code(c.simple_query("CREATE TABLE nowhere (a int)"), "3F000");
    assert_eq!(message(&e), "no schema has been selected to create in");
    assert_eq!(text_value(&mut c, "SELECT current_schema()"), None);
    // Queries report the relation, DDL the schema.
    let e = expect_code(c.simple_query("SELECT * FROM nosuch.t"), "42P01");
    assert_eq!(message(&e), "relation \"nosuch.t\" does not exist");
    let e = expect_code(c.simple_query("DROP TABLE nosuch.t"), "3F000");
    assert_eq!(message(&e), "schema \"nosuch\" does not exist");
    c.batch_execute("DROP TABLE IF EXISTS nosuch.t").expect("if exists");
    // pg_catalog is searched first even when not listed.
    assert_eq!(text_value(&mut c, "SELECT count(*) > 0 FROM pg_class"), Some("t".into()));
}

#[test]
fn create_schema_with_elements_and_views_keep_their_names() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA billing CREATE TABLE invoices (id int PRIMARY KEY, total numeric) CREATE VIEW big AS SELECT id FROM invoices WHERE total > 100;
         INSERT INTO billing.invoices VALUES (1, 50), (2, 500)",
    )
    .expect("schema with elements");
    // The view resolves `invoices` as at creation, whatever the current search path.
    assert_eq!(text_value(&mut c, "SELECT id FROM billing.big"), Some("2".into()));
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_viewdef('billing.big'::regclass)"),
        Some(" SELECT id\n   FROM billing.invoices\n  WHERE (total > (100)::numeric);".into())
    );
    assert_eq!(text_value(&mut c, "SELECT 'billing.invoices'::regclass::text"), Some("billing.invoices".into()));
    let e = expect_code(c.simple_query("CREATE SCHEMA billing"), "42P06");
    assert_eq!(message(&e), "schema \"billing\" already exists");
    let e = expect_code(c.simple_query("CREATE SCHEMA pg_mine"), "42939");
    assert_eq!(message(&e), "unacceptable schema name \"pg_mine\"");
}

/// #505: it was `0A000`, as `EXECUTE` and as a statement of the block.
#[test]
fn create_schema_runs_in_do_blocks() {
    let (_db, mut c) = setup();
    c.batch_execute("DO $$ BEGIN EXECUTE format('CREATE SCHEMA %I', current_user); END $$").expect("EXECUTE");
    assert_eq!(text_value(&mut c, "SELECT current_schema() = current_user"), Some("t".into()));
    c.batch_execute(
        "DO $$ BEGIN
           CREATE SCHEMA direct CREATE TABLE t (id int) CREATE VIEW v AS SELECT id FROM t;
           INSERT INTO direct.t VALUES (7);
         END $$",
    )
    .expect("direct");
    assert_eq!(text_value(&mut c, "SELECT id FROM direct.v"), Some("7".into()));
    let e = expect_code(c.simple_query("DO $$ BEGIN CREATE SCHEMA direct; END $$"), "42P06");
    assert_eq!(message(&e), "schema \"direct\" already exists");
}

/// #612: what `CREATE SCHEMA` refuses in its elements, leaving no schema behind.
#[test]
fn create_schema_refuses_elements_it_cannot_hold() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE outside (a int)").expect("setup");
    for (sql, code, text) in [
        ("CREATE SCHEMA s CREATE TEMP TABLE t (id int)", "42P16", "cannot create temporary relation in non-temporary schema"),
        ("CREATE SCHEMA IF NOT EXISTS s CREATE TABLE t (a int)", "0A000", "CREATE SCHEMA IF NOT EXISTS cannot include schema elements"),
        (
            "CREATE SCHEMA s CREATE TABLE t (a nosuch) CREATE TABLE other.t (a int)",
            "42P15",
            "CREATE specifies a schema (other) different from the one being created (s)",
        ),
        ("CREATE SCHEMA s CREATE INDEX ON outside (a)", "42P01", "relation \"s.outside\" does not exist"),
        ("CREATE SCHEMA s GRANT a TO b", "42601", "syntax error at or near \"TO\""),
    ] {
        let e = expect_code(c.simple_query(sql), code);
        assert_eq!(message(&e), text, "{sql}");
        assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_namespace WHERE nspname = 's'"), Some("0".into()), "{sql}");
    }
}

/// #690: a `CREATE TRIGGER` element was `0A000`. It runs after the tables and views, on one of the new schema.
#[test]
fn create_schema_runs_triggers() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE outside (a int);
         CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a := NEW.a + 1; RETURN NEW; END $$;
         CREATE SCHEMA s
           CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION bump()
           CREATE CONSTRAINT TRIGGER c AFTER INSERT ON s.t FROM outside FOR EACH ROW EXECUTE FUNCTION bump()
           CREATE TABLE t (a int)",
    )
    .expect("triggers");
    assert_eq!(text_value(&mut c, "INSERT INTO s.t VALUES (1) RETURNING a"), Some("2".into()));
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_trigger WHERE tgrelid = 's.t'::regclass"), Some("2".into()));
    let e = expect_code(
        c.simple_query("CREATE SCHEMA s2 CREATE TRIGGER g BEFORE INSERT ON outside FOR EACH ROW EXECUTE FUNCTION bump()"),
        "42P01",
    );
    assert_eq!(message(&e), "relation \"s2.outside\" does not exist");
}

/// #612: a `GRANT` element was `0A000`. It runs last, as the schema's owner.
#[test]
fn create_schema_runs_grants() {
    let (_db, mut c) = setup();
    c.batch_execute("DROP ROLE IF EXISTS se_owner, se_reader; CREATE ROLE se_owner; CREATE ROLE se_reader").expect("roles");
    c.batch_execute(
        "CREATE SCHEMA s AUTHORIZATION se_owner
           GRANT SELECT ON v TO se_reader WITH GRANT OPTION GRANT INSERT ON t TO PUBLIC
           CREATE VIEW v AS SELECT id FROM t CREATE TABLE t (id int)",
    )
    .expect("grants");
    let acl = "SELECT string_agg(relname || relacl::text, ' ' ORDER BY relname) FROM pg_class WHERE relnamespace = 's'::regnamespace";
    assert_eq!(
        text_value(&mut c, acl),
        Some("t{se_owner=arwdDxtm/se_owner,=a/se_owner} v{se_owner=arwdDxtm/se_owner,se_reader=r*/se_owner}".into())
    );
    c.batch_execute("DROP SCHEMA s CASCADE; DROP ROLE se_owner; DROP ROLE se_reader").expect("cleanup");
}

#[test]
fn drop_and_rename_schemas() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; CREATE TABLE app.t (id serial PRIMARY KEY); CREATE TABLE app.u (a int);
         CREATE TABLE public.child (tid int REFERENCES app.t)",
    )
    .expect("setup");
    let e = expect_code(c.simple_query("DROP SCHEMA app"), "2BP01");
    assert_eq!(message(&e), "cannot drop schema app because other objects depend on it");
    let e = expect_code(c.simple_query("DROP SCHEMA nosuch"), "3F000");
    assert_eq!(message(&e), "schema \"nosuch\" does not exist");
    c.batch_execute("ALTER SCHEMA app RENAME TO app2").expect("rename");
    // The serial default follows the schema.
    assert_eq!(text_value(&mut c, "INSERT INTO app2.t DEFAULT VALUES RETURNING id"), Some("1".into()));
    assert_eq!(text_value(&mut c, "SELECT pg_get_serial_sequence('app2.t', 'id')"), Some("app2.t_id_seq".into()));
    c.batch_execute("DROP SCHEMA app2 CASCADE").expect("drop cascade");
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_namespace WHERE nspname LIKE 'app%'"), Some("0".into()));
    // The foreign key referencing the dropped table went with it.
    assert_eq!(
        text_value(&mut c, "SELECT count(*) FROM pg_constraint WHERE conrelid = 'child'::regclass AND contype = 'f'"),
        Some("0".into())
    );
}

#[test]
fn set_schema_moves_tables_with_their_sequences() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE ty2 (id serial, v text); INSERT INTO ty2 (v) VALUES ('a'), ('b'); CREATE SCHEMA other; ALTER TABLE ty2 SET SCHEMA other")
        .expect("set schema");
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM other.ty2"), Some("2".into()));
    assert_eq!(text_value(&mut c, "INSERT INTO other.ty2 (v) VALUES ('c') RETURNING id"), Some("3".into()));
    assert_eq!(text_value(&mut c, "SELECT schemaname FROM pg_sequences WHERE sequencename = 'ty2_id_seq'"), Some("other".into()));
    let e = expect_code(c.simple_query("SELECT * FROM ty2"), "42P01");
    assert_eq!(message(&e), "relation \"ty2\" does not exist");
    c.batch_execute("CREATE TYPE mood AS ENUM ('ok'); ALTER TYPE mood SET SCHEMA other").expect("type set schema");
    assert_eq!(text_value(&mut c, "SELECT 'ok'::other.mood::text"), Some("ok".into()));
    assert_eq!(text_value(&mut c, "SELECT pg_typeof('ok'::other.mood)::text"), Some("other.mood".into()));
}

#[test]
fn temporary_tables_are_private_and_shadow_permanent_ones() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE src (x int); INSERT INTO src VALUES (1), (2), (3); CREATE TEMP TABLE src (x int)").expect("temp");
    assert_eq!(
        texts(&mut c, "SELECT (SELECT count(*) FROM src), (SELECT count(*) FROM public.src)"),
        vec![vec![Some("0".into()), Some("3".into())]]
    );
    assert_eq!(
        text_value(&mut c, "SELECT relpersistence FROM pg_class WHERE relname = 'src' AND relnamespace = pg_my_temp_schema()"),
        Some("t".into())
    );
    c.batch_execute("CREATE TEMP TABLE only_mine (a int)").expect("temp");
    let mut other = db.connect();
    let e = expect_code(other.simple_query("SELECT * FROM only_mine"), "42P01");
    assert_eq!(message(&e), "relation \"only_mine\" does not exist");
    c.batch_execute("DROP TABLE src").expect("drop temp");
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM src"), Some("3".into()));
}

#[test]
fn drop_schema_lists_and_drops_functions_in_creation_order() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA fs; CREATE FUNCTION fs.f(a int, b text) RETURNS int LANGUAGE sql AS 'select 1';
         CREATE TABLE fs.t (a int); CREATE PROCEDURE fs.p(x int) LANGUAGE sql AS 'select 1';
         CREATE SEQUENCE fs.q; CREATE FUNCTION fs.g() RETURNS int LANGUAGE sql AS 'select 1';
         CREATE VIEW fs.v AS SELECT 1 AS x; CREATE MATERIALIZED VIEW fs.mv AS SELECT 1 AS x; CREATE TYPE fs.ty AS ENUM ('a'); CREATE DOMAIN fs.d AS int;
         CREATE FUNCTION fs.tf() RETURNS trigger LANGUAGE plpgsql AS 'begin return new; end';
         CREATE TRIGGER tr BEFORE INSERT ON fs.t FOR EACH ROW EXECUTE FUNCTION fs.tf()",
    )
    .expect("setup");
    let e = expect_code(c.simple_query("DROP SCHEMA fs"), "2BP01");
    assert_eq!(message(&e), "cannot drop schema fs because other objects depend on it");
    let detail = e.as_db_error().and_then(|d| d.detail()).unwrap_or_default().to_owned();
    assert_eq!(
        detail,
        "function fs.f(integer,text) depends on schema fs\ntable fs.t depends on schema fs\nfunction fs.p(integer) depends on schema fs\n\
         sequence fs.q depends on schema fs\nfunction fs.g() depends on schema fs\nview fs.v depends on schema fs\nmaterialized view fs.mv depends on schema fs\n\
         type fs.ty depends on schema fs\ntype fs.d depends on schema fs\nfunction fs.tf() depends on schema fs"
    );
    c.batch_execute("DROP SCHEMA fs CASCADE").expect("cascade");
    assert_eq!(
        text_value(
            &mut c,
            "SELECT count(*) FROM pg_proc WHERE pronamespace NOT IN (SELECT oid FROM pg_namespace) OR proname IN ('f', 'g', 'p', 'tf')"
        ),
        Some("0".into())
    );
}

#[test]
fn drop_schema_without_functions_keeps_other_schemas_functions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA gs; CREATE FUNCTION public.keepme() RETURNS int LANGUAGE sql AS 'select 1'; DROP SCHEMA gs")
        .expect("setup");
    assert_eq!(text_value(&mut c, "SELECT keepme()"), Some("1".into()));
}

#[test]
fn pg_temp_schema_is_created_on_demand() {
    // #213: objects created in pg_temp before any temporary table.
    let (_db, mut c) = setup();
    c.batch_execute("CREATE FUNCTION pg_temp.f() RETURNS int LANGUAGE sql AS 'SELECT 1'").expect("function");
    assert_eq!(text_value(&mut c, "SELECT pg_temp.f()"), Some("1".into()));
    assert_eq!(text_value(&mut c, "SELECT pronamespace = pg_my_temp_schema() FROM pg_proc WHERE proname = 'f'"), Some("t".into()));
    let (_db, mut c) = setup();
    c.batch_execute("CREATE VIEW pg_temp.v AS SELECT 1 AS x").expect("view");
    let (_db, mut c2) = setup();
    c2.batch_execute("CREATE SEQUENCE pg_temp.sq").expect("sequence");
    assert_eq!(text_value(&mut c2, "SELECT relpersistence FROM pg_class WHERE relname = 'sq'"), Some("t".into()));
    let (_db, mut c3) = setup();
    c3.batch_execute("CREATE TYPE pg_temp.ty AS (a int)").expect("type");
    assert_eq!(text_value(&mut c3, "SELECT typnamespace = pg_my_temp_schema() FROM pg_type WHERE typname = 'ty'"), Some("t".into()));
    assert_eq!(text_value(&mut c, "SELECT relpersistence FROM pg_class WHERE relname = 'v'"), Some("t".into()));
}

/// #689: `TEMP` on a view or sequence was dropped, so it was permanent and other sessions saw it.
#[test]
fn temporary_views_and_sequences_belong_to_their_session() {
    let (db, mut c) = setup();
    let mut other = db.connect();
    c.batch_execute(
        "CREATE TEMP VIEW v AS SELECT 1 AS x; CREATE TEMP SEQUENCE q;
         DO $$ BEGIN CREATE TEMP VIEW dv AS SELECT 1 AS x; CREATE TEMP SEQUENCE dq; CREATE TEMP TABLE dt (a int); END $$",
    )
    .expect("temporary relations");
    let count = "SELECT count(*) FROM pg_class WHERE relname IN ('v', 'q', 'dv', 'dq', 'dt') AND relpersistence = 't'
                 AND relnamespace = pg_my_temp_schema()";
    assert_eq!(text_value(&mut c, count), Some("5".into()));
    expect_code(other.simple_query("SELECT * FROM v"), "42P01");
    expect_code(other.simple_query("SELECT nextval('q')"), "42P01");
    c.batch_execute("DISCARD TEMP").expect("discard");
    expect_code(c.simple_query("SELECT * FROM v"), "42P01");
    for sql in ["CREATE TEMP VIEW public.v AS SELECT 1", "CREATE TEMP SEQUENCE public.q", "CREATE SCHEMA s CREATE TEMP VIEW v AS SELECT 1"]
    {
        let e = expect_code(c.simple_query(sql), "42P16");
        assert_eq!(message(&e), "cannot create temporary relation in non-temporary schema", "{sql}");
    }
}

/// #689: a view that reads a temporary relation is temporary, with a notice.
#[test]
fn a_view_of_a_temporary_table_is_temporary() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    raw.query("CREATE TEMP TABLE t (a int)");
    let r = raw.query("CREATE VIEW v AS SELECT * FROM t");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.notices, ["view \"v\" will be a temporary view"]);
    let r = raw.query("CREATE VIEW public.w AS SELECT * FROM v");
    assert_eq!(r.notices, ["view \"w\" will be a temporary view"]);
    assert_eq!(r.errors.len(), 1);
    assert!(raw.query("CREATE TEMP VIEW x AS SELECT * FROM t").notices.is_empty());
    expect_code(c.simple_query("SELECT * FROM v"), "42P01");
}

/// The first relation of a session can name the database and `pg_temp`: that makes the temporary schema too.
#[test]
fn a_name_with_the_database_creates_the_temporary_schema() {
    let (db, mut c) = setup();
    let database = text_value(&mut c, "SELECT quote_ident(current_database())").expect("a database");
    for (kind, rest) in [("TABLE", "(a int)"), ("VIEW", "AS SELECT 1 AS a"), ("SEQUENCE", "")] {
        let mut first = db.connect();
        first.batch_execute(&format!("CREATE TEMP {kind} {database}.pg_temp.r {rest}")).expect(kind);
        let mine = "SELECT relnamespace = pg_my_temp_schema() FROM pg_class WHERE relname = 'r' AND relnamespace = pg_my_temp_schema()";
        assert_eq!(text_value(&mut first, mine), Some("t".into()), "{kind}");
    }
}

/// The end of a session drops its temporary schema with `CASCADE`: a permanent table loses the default that calls a
/// temporary sequence, and a permanent view that does goes.
#[test]
fn the_end_of_a_session_drops_what_uses_its_temporary_objects() {
    let (db, mut c) = setup();
    let mut ending = db.connect();
    ending
        .batch_execute(
            "CREATE TEMP SEQUENCE q; CREATE TABLE p (id int DEFAULT nextval('q'), x int);
             CREATE VIEW v AS SELECT nextval('q')",
        )
        .expect("users of a temporary sequence");
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM pg_attrdef WHERE adrelid = 'p'::regclass"), Some("1".into()));
    drop(ending);
    // PostgreSQL's backend goes on after the client has left.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while text_value(&mut c, "SELECT count(*) FROM pg_class WHERE relname IN ('q', 'v')") != Some("0".into()) {
        assert!(std::time::Instant::now() < deadline, "the temporary objects are still there");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(text_value(&mut c, "INSERT INTO p (x) VALUES (1) RETURNING id IS NULL"), Some("t".into()));
}

/// #731: the end of a session took no locks for that, so it changed a table whose lock another transaction held, and
/// that transaction failed with `40001`. A session that is terminated waits too.
#[test]
fn the_end_of_a_session_waits_for_the_tables_it_changes() {
    for terminated in [false, true] {
        let (db, mut c) = setup();
        let mut ending = db.connect();
        ending.batch_execute("CREATE TEMP SEQUENCE q; CREATE TABLE p (id int DEFAULT nextval('q'), x int)").expect("p");
        let pid: i32 = text_value(&mut ending, "SELECT pg_backend_pid()").expect("pid").parse().expect("a number");
        c.batch_execute("BEGIN; ALTER TABLE p ADD COLUMN y int").expect("the lock on p");
        if terminated {
            assert_eq!(text_value(&mut db.connect(), &format!("SELECT pg_terminate_backend({pid})")), Some("t".into()));
        }
        drop(ending);
        crate::row_lock_waits::wait_until_blocked(&db, pid);
        // With an id: PostgreSQL refuses the default, which calls another session's temporary sequence.
        c.batch_execute("INSERT INTO p (id, x, y) VALUES (0, 1, 2); COMMIT").expect("the holder of the lock commits");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while text_value(&mut c, "SELECT count(*) FROM pg_class WHERE relname = 'q'") != Some("0".into()) {
            assert!(std::time::Instant::now() < deadline, "the temporary sequence is still there");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(text_value(&mut c, "INSERT INTO p (x, y) VALUES (3, 4) RETURNING id IS NULL"), Some("t".into()));
        assert_eq!(text_value(&mut c, "SELECT sum(y) FROM p"), Some("6".into()));
    }
}
