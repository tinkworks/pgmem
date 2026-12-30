//! `regrole`, `pg_default_acl` (ALTER DEFAULT PRIVILEGES stored and applied) and `pg_policies`.
//! Roles are cluster-wide on PostgreSQL: names are unique to this module and dropped at the end.

use crate::support::{TestDb, expect_code, message, setup, text_value, texts};

/// Roles are cluster-wide: the tests of this module run one at a time.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Rows as text; the session user (`postgres` on PostgreSQL) reads as `ME`.
fn rows(c: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    let me = text_value(c, "SELECT current_user").unwrap_or_default();
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into()).replace(&me, "ME")).collect()).collect()
}

fn detail(e: &postgres::Error) -> String {
    e.as_db_error().and_then(|d| d.detail()).unwrap_or_default().to_owned()
}

fn cleanup(c: &mut postgres::Client) {
    for r in ["itr_a", "\"ITR b-2\"", "itr_c"] {
        let _ = c.batch_execute(&format!("DROP OWNED BY {r}"));
        let _ = c.batch_execute(&format!("DROP ROLE IF EXISTS {r}"));
    }
    let _ = c.batch_execute("DROP SCHEMA IF EXISTS itr_s CASCADE");
}

#[test]
fn regrole_input_output_and_casts() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    cleanup(&mut c);
    c.batch_execute("CREATE ROLE itr_a; CREATE ROLE \"ITR b-2\"").expect("roles");
    assert_eq!(
        rows(&mut c, "SELECT current_user::text::regrole, '-'::regrole, '\"ITR b-2\"'::regrole, initcap(current_user::text)::regrole"),
        [["ME", "-", "\"ITR b-2\"", "ME"]]
    );
    assert_eq!(
        rows(&mut c, "SELECT 10::regrole, 0::regrole, 424242::regrole, 424242::oid::regrole::text, '10'::regrole"),
        [["ME", "-", "424242", "424242", "ME"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT to_regrole('nope') IS NULL, to_regrole('itr_a'), to_regrole('\"ITR b-2\"'), to_regrole('public') IS NULL, to_regrole('a.b') IS NULL"
        ),
        [["t", "itr_a", "\"ITR b-2\"", "t", "t"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT 'itr_a'::regrole::oid = (SELECT oid FROM pg_roles WHERE rolname = 'itr_a'), (SELECT oid FROM pg_roles WHERE rolname = 'itr_a')::regrole, pg_typeof('itr_a'::regrole)"
        ),
        [["t", "itr_a", "regrole"]]
    );
    assert_eq!(rows(&mut c, "SELECT oid, typname, typarray FROM pg_type WHERE typname = 'regrole'"), [["4096", "regrole", "4097"]]);
    let e = expect_code(c.simple_query("SELECT 'nosuch_itr'::regrole"), "42704");
    assert_eq!(message(&e), "role \"nosuch_itr\" does not exist");
    let e = expect_code(c.simple_query("SELECT 'public'::regrole"), "42704");
    assert_eq!(message(&e), "role \"public\" does not exist");
    let e = expect_code(c.simple_query("SELECT 'a.b'::regrole"), "42602");
    assert_eq!(message(&e), "invalid name syntax");
    cleanup(&mut c);
}

#[test]
fn regrole_in_catalog_queries() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    cleanup(&mut c);
    c.batch_execute("CREATE ROLE itr_a; CREATE SCHEMA itr_s; CREATE TABLE itr_s.owned (a int); CREATE TABLE itr_s.mine (a int); ALTER TABLE itr_s.owned OWNER TO itr_a")
        .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT relname, relowner::regrole FROM pg_class WHERE relnamespace = 'itr_s'::regnamespace ORDER BY 1"),
        [["mine", "ME"], ["owned", "itr_a"]]
    );
    cleanup(&mut c);
}

#[test]
fn default_acl_is_stored_and_normalised() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    cleanup(&mut c);
    c.batch_execute("CREATE ROLE itr_a; CREATE ROLE \"ITR b-2\"").expect("roles");
    let acl = "SELECT defaclrole::regrole, defaclnamespace::regnamespace, defaclobjtype, defaclacl FROM pg_default_acl ORDER BY 1, 3, 2";
    c.batch_execute("ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT SELECT ON TABLES TO \"ITR b-2\"").expect("grant");
    assert_eq!(rows(&mut c, acl), [["itr_a", "-", "r", "{itr_a=arwdDxtm/itr_a,\"\\\"ITR b-2\\\"=r/itr_a\"}"]]);
    assert_eq!(rows(&mut c, "SELECT oid > 0 FROM pg_default_acl"), [["t"]]);
    // Revoking back to the hard-wired default removes the entry.
    c.batch_execute("ALTER DEFAULT PRIVILEGES FOR ROLE itr_a REVOKE SELECT ON TABLES FROM \"ITR b-2\"").expect("revoke");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_default_acl"), [["0"]]);
    c.batch_execute(
        "ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT SELECT ON TABLES TO \"ITR b-2\" WITH GRANT OPTION;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a IN SCHEMA public GRANT ALL ON SEQUENCES TO PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT USAGE ON TYPES TO itr_a;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT CREATE ON SCHEMAS TO itr_a",
    )
    .expect("more");
    assert_eq!(
        rows(&mut c, acl),
        [
            ["itr_a", "public", "S", "{=rwU/itr_a}"],
            ["itr_a", "-", "f", "{itr_a=X/itr_a}"],
            ["itr_a", "-", "r", "{itr_a=arwdDxtm/itr_a,\"\\\"ITR b-2\\\"=r*/itr_a\"}"],
        ]
    );
    c.batch_execute("ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT EXECUTE ON FUNCTIONS TO PUBLIC").expect("restore functions");
    assert_eq!(rows(&mut c, "SELECT defaclobjtype FROM pg_default_acl ORDER BY 1"), [["S"], ["r"]]);
    // The owner's own privileges can be revoked from the global entry, and come back.
    c.batch_execute("ALTER DEFAULT PRIVILEGES FOR ROLE itr_a REVOKE ALL ON TABLES FROM itr_a").expect("revoke owner");
    assert_eq!(rows(&mut c, "SELECT defaclacl FROM pg_default_acl WHERE defaclobjtype = 'r'"), [["{\"\\\"ITR b-2\\\"=r*/itr_a\"}"]]);
    c.batch_execute("ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT ALL ON TABLES TO itr_a").expect("regrant owner");
    assert_eq!(
        rows(&mut c, "SELECT defaclacl FROM pg_default_acl WHERE defaclobjtype = 'r'"),
        [["{itr_a=arwdDxtm/itr_a,\"\\\"ITR b-2\\\"=r*/itr_a\"}"]]
    );
    // Without FOR ROLE the entry belongs to the current role.
    c.batch_execute("ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO itr_a").expect("current role");
    assert_eq!(rows(&mut c, "SELECT defaclacl FROM pg_default_acl WHERE defaclrole = current_user::text::regrole"), [["{itr_a=r/ME}"]]);
    // Only a member of the role (or a superuser) may change its defaults.
    let me = text_value(&mut c, "SELECT current_user").unwrap_or_default();
    c.batch_execute("CREATE ROLE itr_c").expect("role");
    c.batch_execute("SET ROLE itr_c").expect("set role");
    let e = expect_code(c.batch_execute(&format!("ALTER DEFAULT PRIVILEGES FOR ROLE {me} GRANT SELECT ON TABLES TO itr_c")), "42501");
    assert_eq!(message(&e), "permission denied to change default privileges");
    c.batch_execute("RESET ROLE").expect("reset");
    // DROP OWNED removes the role's entries and the privileges it was granted.
    c.batch_execute("DROP OWNED BY itr_a").expect("drop owned");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_default_acl"), [["0"]]);
    cleanup(&mut c);
}

#[test]
fn default_acl_is_applied_to_new_objects() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    cleanup(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_a; CREATE ROLE \"ITR b-2\"; CREATE SCHEMA itr_s;
         GRANT USAGE, CREATE ON SCHEMA itr_s TO itr_a;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a IN SCHEMA itr_s GRANT SELECT, INSERT ON TABLES TO \"ITR b-2\";
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT SELECT ON TABLES TO PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT USAGE ON SEQUENCES TO \"ITR b-2\";
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a IN SCHEMA itr_s GRANT UPDATE ON SEQUENCES TO \"ITR b-2\";
         SET ROLE itr_a;
         CREATE TABLE itr_s.t1 (a serial);
         CREATE VIEW itr_s.v1 AS SELECT 1 AS x;
         RESET ROLE;
         CREATE TABLE itr_s.by_me (a int)",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT relname, relowner::regrole, relacl FROM pg_class WHERE relnamespace = 'itr_s'::regnamespace AND relkind IN ('r', 'v', 'S') ORDER BY 1"
        ),
        [
            ["by_me", "ME", "NULL"],
            ["t1", "itr_a", "{=r/itr_a,itr_a=arwdDxtm/itr_a,\"\\\"ITR b-2\\\"=ar/itr_a\"}"],
            ["t1_a_seq", "itr_a", "{itr_a=rwU/itr_a,\"\\\"ITR b-2\\\"=wU/itr_a\"}"],
            ["v1", "itr_a", "{=r/itr_a,itr_a=arwdDxtm/itr_a,\"\\\"ITR b-2\\\"=ar/itr_a\"}"],
        ]
    );
    cleanup(&mut c);
}

/// Default privileges on functions, types and schemas, and an owner's own revoked ones, reach
/// new objects, and the owners show in the catalogs (#201). The corpus has the details
/// (`conformance/catalog/default_privileges.slt`).
#[test]
fn default_acl_is_applied_to_functions_types_and_schemas() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    cleanup(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_a; CREATE ROLE itr_c; CREATE SCHEMA itr_s AUTHORIZATION itr_a; GRANT USAGE ON SCHEMA itr_s TO itr_c;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a REVOKE USAGE ON TYPES FROM PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a REVOKE INSERT ON TABLES FROM itr_a;
         SET ROLE itr_a;
         CREATE FUNCTION itr_s.f() RETURNS int LANGUAGE sql AS 'select 1';
         CREATE TYPE itr_s.e AS ENUM ('x');
         CREATE TABLE itr_s.t (a int);
         CREATE TYPE itr_s.before AS (a int);
         RESET ROLE",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT p.proowner::regrole, p.proacl, t.typowner::regrole, t.typacl, n.nspowner::regrole, n.nspacl
             FROM pg_proc p, pg_type t, pg_namespace n WHERE p.proname = 'f' AND p.pronamespace = n.oid
             AND t.typname = 'e' AND t.typnamespace = n.oid AND n.nspname = 'itr_s'"
        ),
        [["itr_a", "{itr_a=X/itr_a}", "itr_a", "{itr_a=U/itr_a}", "itr_a", "{itr_a=UC/itr_a,itr_c=U/itr_a}"]]
    );
    for (role, sql, message_text) in [
        ("itr_c", "SELECT itr_s.f()", "permission denied for function f"),
        ("itr_c", "CREATE TEMP TABLE x (a itr_s.e)", "permission denied for type itr_s.e"),
        ("itr_a", "INSERT INTO itr_s.t VALUES (1)", "permission denied for table t"),
    ] {
        c.batch_execute(&format!("SET ROLE {role}")).expect("set role");
        let e = expect_code(c.batch_execute(sql), "42501");
        assert_eq!(message(&e), message_text, "{sql}");
    }
    c.batch_execute("RESET ROLE; GRANT USAGE ON TYPE itr_s.e TO itr_c").expect("grant");
    c.batch_execute("SET ROLE itr_c; CREATE TEMP TABLE x (a itr_s.e); DROP TABLE x; RESET ROLE").expect("granted type");
    // The owner's own ACL entries are not dependencies; its types and schemas are.
    let e = expect_code(c.batch_execute("DROP ROLE itr_c"), "2BP01");
    assert_eq!(detail(&e), "privileges for schema itr_s\nprivileges for type itr_s.e");
    c.batch_execute(
        "ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT EXECUTE ON FUNCTIONS TO PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT USAGE ON TYPES TO PUBLIC;
         ALTER DEFAULT PRIVILEGES FOR ROLE itr_a GRANT INSERT ON TABLES TO itr_a",
    )
    .expect("defaults again");
    let e = expect_code(c.batch_execute("DROP ROLE itr_a"), "2BP01");
    assert_eq!(
        detail(&e),
        "owner of schema itr_s\nowner of function itr_s.f()\nowner of type itr_s.e\nowner of table itr_s.t\nowner of type itr_s.before"
    );
    // DROP OWNED drops them, unless something it does not drop depends on them.
    c.batch_execute("CREATE TABLE itr_s.other (a int)").expect("another owner's table");
    let e = expect_code(c.batch_execute("DROP OWNED BY itr_a"), "2BP01");
    assert_eq!(message(&e), "cannot drop desired object(s) because other objects depend on them");
    assert_eq!(detail(&e), "table itr_s.other depends on schema itr_s");
    c.batch_execute("DROP OWNED BY itr_a CASCADE; DROP ROLE itr_a").expect("drop owned");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_namespace WHERE nspname = 'itr_s'"), [["0"]]);
    cleanup(&mut c);
}

fn login(db: &TestDb, role: &str) -> postgres::Client {
    let mut cfg: postgres::Config = db.conninfo().parse().expect("conninfo");
    cfg.user(role).connect(postgres::NoTls).expect("connect as the role")
}

const LOGIN_ROLES: &[&str] = &["itr_app", "itr_admin", "itr_aud"];

fn drop_login_roles(c: &mut postgres::Client) {
    let _ = c.batch_execute("RESET ROLE; DROP SCHEMA IF EXISTS itr_l CASCADE; DROP SCHEMA IF EXISTS itr_l2 CASCADE");
    for r in LOGIN_ROLES {
        let _ = c.batch_execute(&format!("DROP OWNED BY {r} CASCADE"));
        let _ = c.batch_execute(&format!("DROP ROLE IF EXISTS {r}"));
    }
}

/// A role that logs in itself is neither the database's owner nor that of others' objects.
#[test]
fn direct_login_owns_only_its_objects() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (db, mut c) = setup();
    drop_login_roles(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_app LOGIN; CREATE ROLE itr_aud; CREATE SCHEMA itr_l; GRANT USAGE, CREATE ON SCHEMA itr_l TO itr_app;
         CREATE TABLE itr_l.secrets (a int); INSERT INTO itr_l.secrets VALUES (7);
         DO $$ BEGIN CREATE TABLE itr_l.in_do (a int); END $$;
         CREATE TYPE itr_l.mood AS ENUM ('a'); REVOKE USAGE ON TYPE itr_l.mood FROM PUBLIC;
         CREATE FUNCTION itr_l.peek() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT a FROM itr_l.secrets'",
    )
    .expect("setup");
    let mut app = login(&db, "itr_app");
    let e = expect_code(app.batch_execute("CREATE SCHEMA itr_l2"), "42501");
    assert!(message(&e).starts_with("permission denied for database "), "{}", message(&e));
    let refused = [
        ("SELECT * FROM itr_l.secrets", "permission denied for table secrets"),
        ("SELECT * FROM itr_l.in_do", "permission denied for table in_do"),
        ("ALTER TABLE itr_l.secrets ADD COLUMN b int", "must be owner of table secrets"),
        ("CREATE TYPE itr_l.moods AS RANGE (subtype = itr_l.mood)", "permission denied for type itr_l.mood"),
    ];
    for (sql, want) in refused {
        let e = expect_code(app.batch_execute(sql), "42501");
        assert_eq!(message(&e), want, "{sql}");
    }
    // A SECURITY DEFINER function runs as the role that created it, before and after the
    // table has an ACL.
    assert_eq!(rows(&mut app, "SELECT itr_l.peek()"), [["7"]]);
    c.batch_execute("GRANT SELECT ON itr_l.secrets TO itr_aud").expect("grant");
    assert_eq!(rows(&mut app, "SELECT itr_l.peek()"), [["7"]]);
    // Its own objects stay its own, in every session.
    app.batch_execute(
        "CREATE TABLE itr_l.own (a int); ALTER TABLE itr_l.own ADD COLUMN b serial; INSERT INTO itr_l.own (a) VALUES (1);
         GRANT SELECT ON itr_l.own TO itr_aud; SELECT * FROM itr_l.own",
    )
    .expect("own table");
    assert_eq!(
        rows(&mut c, "SELECT relname, relowner::regrole FROM pg_class WHERE relname IN ('own', 'own_b_seq') ORDER BY 1"),
        [["own", "itr_app"], ["own_b_seq", "itr_app"]]
    );
    assert_eq!(rows(&mut c, "SELECT relacl FROM pg_class WHERE relname = 'own'"), [["{itr_app=arwdDxtm/itr_app,itr_aud=r/itr_app}"]]);
    drop(app);
    drop_login_roles(&mut c);
}

/// A view and a SECURITY DEFINER function of the bootstrap superuser skip row-level security
/// for a role that logs in itself.
#[test]
fn direct_login_reads_policies_as_the_owner() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (db, mut c) = setup();
    drop_login_roles(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_app LOGIN; CREATE ROLE itr_aud; CREATE SCHEMA itr_l; GRANT USAGE ON SCHEMA itr_l TO itr_app;
         CREATE TABLE itr_l.t (a int); INSERT INTO itr_l.t VALUES (1), (2);
         ALTER TABLE itr_l.t OWNER TO itr_aud; ALTER TABLE itr_l.t ENABLE ROW LEVEL SECURITY;
         CREATE VIEW itr_l.v AS SELECT * FROM itr_l.t; GRANT SELECT ON itr_l.v TO itr_app;
         CREATE FUNCTION itr_l.n() RETURNS bigint LANGUAGE sql SECURITY DEFINER AS 'SELECT count(*) FROM itr_l.t'",
    )
    .expect("setup");
    let mut app = login(&db, "itr_app");
    assert_eq!(rows(&mut app, "SELECT count(*), itr_l.n() FROM itr_l.v"), [["2", "2"]]);
    drop(app);
    drop_login_roles(&mut c);
}

/// In a SECURITY DEFINER function of the bootstrap superuser, AUTHORIZATION takes the owner, as
/// CURRENT_USER and by name, when another role is logged in. A missing role is still refused.
#[test]
fn definer_function_creates_a_schema_for_the_bootstrap_superuser() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (db, mut c) = setup();
    drop_login_roles(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_app LOGIN;
         CREATE FUNCTION itr_mk(who text) RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS
         $$ BEGIN EXECUTE 'CREATE SCHEMA itr_l AUTHORIZATION ' || who; END $$",
    )
    .expect("setup");
    let me = text_value(&mut c, "SELECT quote_ident(current_user)").unwrap_or_default();
    let mut app = login(&db, "itr_app");
    for who in ["CURRENT_USER", "CURRENT_ROLE", me.as_str()] {
        app.batch_execute(&format!("SELECT itr_mk('{who}')")).expect(who);
        assert_eq!(rows(&mut c, "SELECT nspowner::regrole FROM pg_namespace WHERE nspname = 'itr_l'"), [["ME"]], "{who}");
        c.batch_execute("DROP SCHEMA itr_l").expect("drop schema");
    }
    let e = expect_code(app.batch_execute("SELECT itr_mk('itr_nobody')"), "42704");
    assert_eq!(message(&e), "role \"itr_nobody\" does not exist");
    drop(app);
    c.batch_execute("DROP FUNCTION itr_mk(text)").expect("drop function");
    drop_login_roles(&mut c);
}

/// A second superuser that logs in itself names the bootstrap superuser in AUTHORIZATION, OWNER TO and
/// SET ROLE; a role that is no superuser may name it but gets nothing by it.
#[test]
fn another_superuser_names_the_bootstrap_superuser() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (db, mut c) = setup();
    drop_login_roles(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_app LOGIN; CREATE ROLE itr_admin LOGIN SUPERUSER; CREATE SCHEMA itr_l; GRANT USAGE ON SCHEMA itr_l TO itr_app;
         CREATE TABLE itr_l.t (a int); ALTER TABLE itr_l.t OWNER TO itr_app;
         CREATE TABLE itr_l.p (a int); INSERT INTO itr_l.p VALUES (1); ALTER TABLE itr_l.p OWNER TO itr_app;
         ALTER TABLE itr_l.p ENABLE ROW LEVEL SECURITY",
    )
    .expect("setup");
    let me = text_value(&mut c, "SELECT quote_ident(current_user)").unwrap_or_default();
    let bare = text_value(&mut c, "SELECT current_user").unwrap_or_default();
    let mut admin = login(&db, "itr_admin");
    admin.batch_execute(&format!("CREATE SCHEMA itr_l2 AUTHORIZATION {me}")).expect("authorization");
    admin.batch_execute(&format!("ALTER TABLE itr_l.t OWNER TO {me}")).expect("owner to");
    assert_eq!(rows(&mut c, "SELECT nspowner::regrole FROM pg_namespace WHERE nspname = 'itr_l2'"), [["ME"]]);
    assert_eq!(rows(&mut c, "SELECT relowner::regrole FROM pg_class WHERE oid = 'itr_l.t'::regclass"), [["ME"]]);
    admin.batch_execute(&format!("CREATE POLICY itr_pol ON itr_l.p TO {me}")).expect("policy");
    assert_eq!(texts(&mut admin, "SELECT polroles FROM pg_policy WHERE polname = 'itr_pol'"), [[Some("{10}".to_owned())]]);
    // As the bootstrap superuser it is still one: policies and missing grants do not stop it.
    admin.batch_execute(&format!("SET ROLE {me}")).expect("set role");
    assert_eq!(rows(&mut admin, "SELECT a FROM itr_l.p"), [["1"]]);
    admin.batch_execute("RESET ROLE").expect("reset role");
    let e = expect_code(admin.batch_execute("CREATE SCHEMA itr_l3 AUTHORIZATION itr_nobody"), "42704");
    assert_eq!(message(&e), "role \"itr_nobody\" does not exist");
    let e = expect_code(admin.batch_execute(&format!("CREATE ROLE {me}")), "42710");
    assert_eq!(message(&e), format!("role \"{bare}\" already exists"));
    drop(admin);
    let mut app = login(&db, "itr_app");
    let e = expect_code(app.batch_execute(&format!("SET ROLE {me}")), "42501");
    assert_eq!(message(&e), format!("permission denied to set role \"{bare}\""));
    let e = expect_code(app.batch_execute(&format!("ALTER TABLE itr_l.p OWNER TO {me}")), "42501");
    assert_eq!(message(&e), format!("must be able to SET ROLE \"{bare}\""));
    drop(app);
    drop_login_roles(&mut c);
}

/// pgmem lets any name log in. One that connected before its role exists is not the bootstrap superuser's:
/// a second superuser can still create the role. PostgreSQL refuses that connection, so this runs on pgmem
/// alone.
#[test]
fn a_name_that_only_connected_is_free_for_another_superuser() {
    let db = TestDb::pgmem();
    let mut c = db.connect();
    c.batch_execute("CREATE ROLE itr_admin LOGIN SUPERUSER CREATEDB; CREATE ROLE itr_old").expect("roles");
    let mut early = login(&db, "itr_app");
    // A role it did not commit does not count either.
    early.batch_execute("BEGIN; CREATE ROLE itr_other; ROLLBACK").expect("rolled back");
    let mut admin = login(&db, "itr_admin");
    let e = expect_code(admin.batch_execute("SET ROLE itr_app"), "22023");
    assert_eq!(message(&e), "role \"itr_app\" does not exist");
    admin.batch_execute("CREATE ROLE itr_app LOGIN").expect("create");
    admin.batch_execute("DROP ROLE itr_app").expect("drop");
    drop(login(&db, "itr_app"));
    admin.batch_execute("ALTER ROLE itr_old RENAME TO itr_app").expect("rename");
    // The one that created roles is known, also from a function's CREATE ROLE.
    let mut other = login(&db, "itr_boot");
    other
        .batch_execute("CREATE FUNCTION itr_f() RETURNS int LANGUAGE plpgsql AS 'BEGIN CREATE ROLE itr_new; RETURN 1; END'")
        .expect("function");
    other.batch_execute("SELECT itr_f()").expect("call");
    admin.batch_execute("SET ROLE itr_boot").expect("set role");
}

/// A CREATE ROLE that a savepoint or an exception block undid does not count either, whatever else the
/// transaction commits; one from before the savepoint does. On pgmem alone, as the test above.
#[test]
fn a_create_role_undone_by_a_savepoint_leaves_the_name_free() {
    let db = TestDb::pgmem();
    let mut c = db.connect();
    c.batch_execute("CREATE ROLE itr_admin LOGIN SUPERUSER").expect("role");
    let mut admin = login(&db, "itr_admin");
    let undone = "BEGIN; SAVEPOINT s; CREATE ROLE itr_x; ROLLBACK TO s; CREATE TABLE itr_t1 (a int); COMMIT";
    login(&db, "itr_app").batch_execute(undone).expect("savepoint");
    admin.batch_execute("CREATE ROLE itr_app").expect("free after ROLLBACK TO");
    let caught = "DO $$ BEGIN
            BEGIN CREATE ROLE itr_x; RAISE EXCEPTION 'undo'; EXCEPTION WHEN raise_exception THEN NULL; END;
            CREATE TABLE itr_t2 (a int);
        END $$";
    login(&db, "itr_app2").batch_execute(caught).expect("exception block");
    admin.batch_execute("CREATE ROLE itr_app2").expect("free after an exception block");
    let kept = "BEGIN; CREATE ROLE itr_y; SAVEPOINT s; CREATE ROLE itr_x; ROLLBACK TO s; COMMIT";
    login(&db, "itr_boot").batch_execute(kept).expect("role before the savepoint");
    let e = expect_code(admin.batch_execute("CREATE ROLE itr_boot"), "42710");
    assert_eq!(message(&e), "role \"itr_boot\" already exists");
}

/// OWNER TO by another superuser than the one that created the object rewrites its ACL.
#[test]
fn another_superuser_changes_the_owner() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (db, mut c) = setup();
    drop_login_roles(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_app LOGIN; CREATE ROLE itr_admin LOGIN SUPERUSER; CREATE ROLE itr_aud; CREATE SCHEMA itr_l;
         GRANT USAGE ON SCHEMA itr_l TO itr_app; CREATE TABLE itr_l.t (a int); GRANT SELECT ON itr_l.t TO itr_aud",
    )
    .expect("setup");
    let mut admin = login(&db, "itr_admin");
    admin.batch_execute("ALTER TABLE itr_l.t OWNER TO itr_app").expect("owner to");
    drop(admin);
    assert_eq!(rows(&mut c, "SELECT relacl FROM pg_class WHERE relname = 't'"), [["{itr_app=arwdDxtm/itr_app,itr_aud=r/itr_app}"]]);
    let mut app = login(&db, "itr_app");
    app.batch_execute("INSERT INTO itr_l.t VALUES (1); SELECT * FROM itr_l.t").expect("the new owner");
    drop(app);
    let me = text_value(&mut c, "SELECT current_user").unwrap_or_default();
    for (sql, what) in [("DROP OWNED BY CURRENT_USER", "drop"), ("REASSIGN OWNED BY CURRENT_USER TO itr_aud", "reassign ownership of")] {
        let e = expect_code(c.batch_execute(sql), "2BP01");
        assert_eq!(
            message(&e),
            format!("cannot {what} objects owned by role {me} because they are required by the database system"),
            "{sql}"
        );
    }
    drop_login_roles(&mut c);
}

/// The elements of CREATE SCHEMA ... AUTHORIZATION are created by the schema's owner.
#[test]
fn schema_elements_belong_to_the_authorized_role() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    drop_login_roles(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_app; CREATE ROLE itr_aud; ALTER DEFAULT PRIVILEGES FOR ROLE itr_app GRANT SELECT ON TABLES TO itr_aud;
         CREATE TYPE mood AS ENUM ('a'); REVOKE USAGE ON TYPE mood FROM PUBLIC;
         CREATE SCHEMA itr_l AUTHORIZATION itr_app CREATE TABLE t (a serial) CREATE VIEW v AS SELECT 1 AS x",
    )
    .expect("schema with elements");
    assert_eq!(
        rows(
            &mut c,
            "SELECT relname, relowner::regrole, relacl FROM pg_class WHERE relnamespace = 'itr_l'::regnamespace AND relkind <> 'i' ORDER BY 1"
        ),
        [
            ["t", "itr_app", "{itr_app=arwdDxtm/itr_app,itr_aud=r/itr_app}"],
            ["t_a_seq", "itr_app", "NULL"],
            ["v", "itr_app", "{itr_app=arwdDxtm/itr_app,itr_aud=r/itr_app}"],
        ]
    );
    let e = expect_code(c.batch_execute("CREATE SCHEMA itr_l2 AUTHORIZATION itr_app CREATE TABLE t (m public.mood)"), "42501");
    assert_eq!(message(&e), "permission denied for type mood");
    assert_eq!(rows(&mut c, "SELECT current_user"), [["ME"]]);
    c.batch_execute("DROP TYPE mood").expect("drop type");
    drop_login_roles(&mut c);
}

/// The role of CREATE SCHEMA ... AUTHORIZATION has to exist and the current role be a member of it; the
/// schema's owner needs REFERENCES on the tables its foreign keys name.
#[test]
fn schema_authorization_and_references_are_checked() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    drop_login_roles(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_app; CREATE ROLE itr_aud; CREATE TABLE itr_base (a int PRIMARY KEY);
         DO $$ BEGIN EXECUTE format('GRANT CREATE ON DATABASE %I TO itr_app', current_database()); END $$",
    )
    .expect("roles");
    let mut refused = |sql: &str, code: &str, text: &str| {
        let e = expect_code(c.batch_execute(sql), code);
        assert_eq!(message(&e), text, "{sql}");
    };
    refused("CREATE SCHEMA itr_l AUTHORIZATION itr_nobody", "42704", "role \"itr_nobody\" does not exist");
    let references = "CREATE TABLE t (a int REFERENCES public.itr_base)";
    refused(&format!("CREATE SCHEMA itr_l AUTHORIZATION itr_app {references}"), "42501", "permission denied for table itr_base");
    refused("SET ROLE itr_app; CREATE SCHEMA itr_l AUTHORIZATION itr_aud", "42501", "must be able to SET ROLE \"itr_aud\"");
    refused(&format!("SET ROLE itr_app; CREATE SCHEMA itr_l {references}"), "42501", "permission denied for table itr_base");
    c.batch_execute(&format!(
        "RESET ROLE; GRANT REFERENCES (a) ON itr_base TO itr_app; SET ROLE itr_app; CREATE SCHEMA itr_l AUTHORIZATION CURRENT_USER {references};
         RESET ROLE"
    ))
    .expect("a grant on the key's column is enough");
    assert_eq!(rows(&mut c, "SELECT nspowner::regrole FROM pg_namespace WHERE nspname = 'itr_l'"), [["itr_app"]]);
    c.batch_execute("DROP SCHEMA itr_l CASCADE; DROP TABLE itr_base").expect("drop");
    drop_login_roles(&mut c);
}

/// `DROP OWNED` names what outside the role's own objects keeps its types, all of it at once,
/// and a range type counts as one object with its multirange type.
#[test]
fn drop_owned_takes_types_together() {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_db, mut c) = setup();
    cleanup(&mut c);
    c.batch_execute(
        "CREATE ROLE itr_a; CREATE SCHEMA itr_s; GRANT ALL ON SCHEMA itr_s TO itr_a; SET ROLE itr_a;
         CREATE TYPE itr_s.floatrange AS RANGE (subtype = float8); RESET ROLE; CREATE TABLE itr_s.ext (b itr_s.floatmultirange)",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP ROLE itr_a"), "2BP01");
    assert_eq!(detail(&e), "privileges for schema itr_s\nowner of type itr_s.floatrange");
    c.batch_execute("SET search_path = itr_s").expect("search_path");
    let e = expect_code(c.batch_execute("DROP OWNED BY itr_a"), "2BP01");
    assert_eq!(message(&e), "cannot drop type floatrange because other objects depend on it");
    assert_eq!(detail(&e), "column b of table ext depends on type floatmultirange");
    c.batch_execute(
        "SET ROLE itr_a; CREATE TYPE mood AS ENUM ('a'); CREATE TYPE person AS (m mood); CREATE DOMAIN happy AS mood; RESET ROLE;
         DROP TABLE ext; CREATE TABLE ext (p person, h happy)",
    )
    .expect("types over types");
    let e = expect_code(c.batch_execute("DROP OWNED BY itr_a"), "2BP01");
    assert_eq!(message(&e), "cannot drop desired object(s) because other objects depend on them");
    assert_eq!(detail(&e), "column p of table ext depends on type person\ncolumn h of table ext depends on type happy");
    c.batch_execute("DROP TABLE ext; DROP OWNED BY itr_a; DROP ROLE itr_a").expect("drop owned");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_type WHERE typnamespace = 'itr_s'::regnamespace"), [["0"]]);
    c.batch_execute("RESET search_path").expect("reset");
    cleanup(&mut c);
}

/// ACL columns are `aclitem[]` on the wire; the type has no binary format.
#[test]
fn aclitem_on_the_wire() {
    let (_db, mut c) = setup();
    let stmt = c.prepare("SELECT relacl, relacl[1] FROM pg_class").expect("prepare");
    let oids: Vec<u32> = stmt.columns().iter().map(|col| col.type_().oid()).collect();
    assert_eq!(oids, [1034, 1033]);
    let e = expect_code(c.query("SELECT acldefault('n', 10)", &[]), "42883");
    assert_eq!(message(&e), "no binary output function available for type aclitem");
}

#[test]
fn pg_policies_exists_with_postgres_columns() {
    let (_db, mut c) = setup();
    let stmt = c.prepare("SELECT * FROM pg_policies").expect("prepare");
    let cols: Vec<(String, String)> = stmt.columns().iter().map(|col| (col.name().to_owned(), col.type_().name().to_owned())).collect();
    let want = [
        ("schemaname", "name"),
        ("tablename", "name"),
        ("policyname", "name"),
        ("permissive", "text"),
        ("roles", "_name"),
        ("cmd", "text"),
        ("qual", "text"),
        ("with_check", "text"),
    ];
    assert_eq!(cols, want.map(|(n, t)| (n.to_owned(), t.to_owned())));
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_policies"), [["0"]]);
}
