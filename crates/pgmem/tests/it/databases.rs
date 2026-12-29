use crate::support::{TestDb, expect_code, wait_for_end};
use postgres::{Client, NoTls};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

fn dbname(conninfo: &str, name: &str) -> String {
    let mut parts: Vec<String> = conninfo.split_whitespace().filter(|part| !part.starts_with("dbname=")).map(str::to_owned).collect();
    parts.push(format!("dbname={name}"));
    parts.join(" ")
}

fn name(prefix: &str) -> String {
    format!("{prefix}_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

#[test]
fn create_template_and_drop_databases() {
    let db = TestDb::new();
    let mut admin = db.connect();
    let template = name("template");
    let copy = name("copy");
    admin.batch_execute(&format!("CREATE DATABASE {template}")).expect("database test operation");
    {
        let mut template_client = Client::connect(&dbname(db.conninfo(), &template), NoTls).expect("database test operation");
        template_client.batch_execute("CREATE TABLE t (i int); INSERT INTO t VALUES (7)").expect("database test operation");
    }
    admin.batch_execute(&format!("CREATE DATABASE {copy} TEMPLATE {template}")).expect("database test operation");
    let mut copied = Client::connect(&dbname(db.conninfo(), &copy), NoTls).expect("database test operation");
    assert_eq!(copied.query_one("SELECT i FROM t", &[]).expect("database test operation").get::<_, i32>(0), 7);
    let mut template_client = Client::connect(&dbname(db.conninfo(), &template), NoTls).expect("database test operation");
    expect_code(admin.batch_execute(&format!("DROP DATABASE {template}")), "55006");
    admin.batch_execute(&format!("DROP DATABASE {template} WITH (FORCE)")).expect("database test operation");
    expect_code(Err::<(), _>(wait_for_end(&mut template_client)), "57P01");
    admin.batch_execute(&format!("DROP DATABASE {copy} WITH (FORCE)")).expect("database test operation");
}

#[test]
fn database_catalog_and_startup_selection() {
    let db = TestDb::new();
    let mut admin = db.connect();
    let target = name("target");
    admin.batch_execute(&format!("CREATE DATABASE {target}")).expect("database test operation");
    let mut selected = Client::connect(&dbname(db.conninfo(), &target), NoTls).expect("database test operation");
    selected.batch_execute("CREATE TABLE only_here (i int)").expect("database test operation");
    let current =
        admin.query_one("SELECT to_regclass('only_here')::text", &[]).expect("database test operation").get::<_, Option<String>>(0);
    assert_eq!(current, None);
    let names: Vec<String> =
        admin.query("SELECT datname FROM pg_database", &[]).expect("database test operation").into_iter().map(|r| r.get(0)).collect();
    assert!(names.contains(&target));
    if !db.is_real_postgres() {
        let pgmem_oid: u32 = admin.query_one("SELECT oid FROM pg_database WHERE datname = 'pgmem'", &[]).expect("pgmem OID").get(0);
        assert_eq!(pgmem_oid, 5);
    }
    assert!(names.contains(&"postgres".to_owned()));
    expect_code(admin.batch_execute(&format!("DROP DATABASE {target}")), "55006");
    admin.batch_execute(&format!("DROP DATABASE {target} WITH (FORCE)")).expect("database test operation");
    expect_code(Err::<(), _>(wait_for_end(&mut selected)), "57P01");
}

#[test]
fn postgres_startup_selects_its_own_database() {
    let db = TestDb::new();
    let target = name("from_postgres");
    let mut postgres_db = Client::connect(&dbname(db.conninfo(), "postgres"), NoTls).expect("database test operation");
    postgres_db.batch_execute(&format!("CREATE DATABASE {target}")).expect("database test operation");
    let mut selected = Client::connect(&dbname(db.conninfo(), &target), NoTls).expect("database test operation");
    selected.batch_execute("CREATE TABLE only_in_target (i int)").expect("database test operation");
    let default_db = if db.is_real_postgres() { "postgres" } else { "pgmem" };
    let mut pgmem_db = Client::connect(&dbname(db.conninfo(), default_db), NoTls).expect("database test operation");
    assert_eq!(
        pgmem_db.query_one("SELECT to_regclass('only_in_target')::text", &[]).expect("database test operation").get::<_, Option<String>>(0),
        None
    );
    postgres_db.batch_execute(&format!("DROP DATABASE {target} WITH (FORCE)")).expect("database test operation");
}

#[test]
fn startup_defaults_to_user_and_dropped_database_stays_dropped() {
    let db = TestDb::new();
    let conn = db.conninfo().split_whitespace().filter(|part| !part.starts_with("dbname=")).collect::<Vec<_>>().join(" ");
    let mut defaulted = Client::connect(&format!("{conn} user=postgres"), NoTls).expect("default database");
    assert_eq!(defaulted.query_one("SELECT current_database()", &[]).expect("current database").get::<_, String>(0), "postgres");
    let missing_user = match Client::connect(&format!("{conn} user={}", name("unknown_user")), NoTls) {
        Ok(_) => panic!("unknown user unexpectedly selected a database"),
        Err(error) => error,
    };
    let message = missing_user.as_db_error().map_or_else(|| missing_user.to_string(), |e| e.message().to_owned());
    assert!(message.contains("does not exist"), "{message}");
    let mut postgres = Client::connect(&dbname(db.conninfo(), "postgres"), NoTls).expect("postgres connection");
    let fresh = name("dropped");
    postgres.batch_execute(&format!("CREATE DATABASE {fresh}")).expect("create database");
    postgres.batch_execute(&format!("DROP DATABASE {fresh} WITH (FORCE)")).expect("drop database");
    let error = match Client::connect(&dbname(db.conninfo(), &fresh), NoTls) {
        Ok(_) => panic!("connection to dropped database unexpectedly succeeded"),
        Err(error) => error,
    };
    assert_eq!(error.as_db_error().expect("database error").code().code(), "3D000");
}

#[test]
fn embedded_database_catalog() {
    let db = pgmem::Embedded::new();
    let mut session = db.session();
    session.query("CREATE DATABASE embedded_child").expect("database test operation");
    let names: Vec<_> = session
        .query("SELECT datname FROM pg_database ORDER BY datname")
        .expect("database test operation")
        .rows
        .into_iter()
        .map(|row| row[0].clone().expect("database test operation"))
        .collect();
    assert!(names.contains(&"pgmem".to_owned()));
    assert!(names.contains(&"embedded_child".to_owned()));
    let fork = db.fork();
    let mut fork_session = fork.session();
    fork_session.query("CREATE DATABASE fork_child").expect("create fork database");
    session.query("CREATE DATABASE root_child").expect("create root database");
    let fork_names: Vec<_> = fork_session
        .query("SELECT datname FROM pg_database")
        .expect("read fork databases")
        .rows
        .into_iter()
        .map(|r| r[0].clone().expect("database name"))
        .collect();
    let root_names: Vec<_> = session
        .query("SELECT datname FROM pg_database")
        .expect("read root databases")
        .rows
        .into_iter()
        .map(|r| r[0].clone().expect("database name"))
        .collect();
    assert!(fork_names.contains(&"fork_child".into()));
    assert!(!fork_names.contains(&"root_child".into()));
    assert!(root_names.contains(&"root_child".into()));
    assert!(!root_names.contains(&"fork_child".into()));
    for (names, mut session) in [(fork_names, fork_session), (root_names, session)] {
        let unique = session.query("SELECT count(DISTINCT oid) = count(*) FROM pg_database").expect("read database OIDs");
        assert_eq!(unique.rows[0][0].as_deref(), Some("t"), "{names:?}");
    }
}

#[test]
fn unknown_database_is_rejected_at_startup() {
    let db = TestDb::new();
    let missing = name("missing");
    let error = match Client::connect(&dbname(db.conninfo(), &missing), NoTls) {
        Ok(_) => panic!("connection to unknown database unexpectedly succeeded"),
        Err(error) => error,
    };
    let message = error.as_db_error().map_or_else(|| error.to_string(), |e| e.message().to_owned());
    assert!(message.contains("does not exist"), "{message}");
}

fn owner_of(client: &mut Client, database: &str) -> String {
    let sql = "SELECT pg_get_userbyid(datdba)::text FROM pg_database WHERE datname = $1::text";
    client.query_one(sql, &[&database]).expect("database owner").get(0)
}

/// A dropped database no longer counts as its owner's, whichever database it was dropped from.
#[test]
fn dropped_database_releases_its_owner() {
    let db = TestDb::new();
    let mut admin = db.connect();
    let mut elsewhere = Client::connect(&dbname(db.conninfo(), "postgres"), NoTls).expect("postgres connection");
    for from_elsewhere in [false, true] {
        let (owner, target) = (name("db_owner"), name("owned"));
        admin.batch_execute(&format!("CREATE ROLE {owner}")).expect("role");
        admin.batch_execute(&format!("CREATE DATABASE {target}")).expect("create");
        admin.batch_execute(&format!("ALTER DATABASE {target} OWNER TO {owner}")).expect("owner");
        assert_eq!(owner_of(&mut admin, &target), owner);
        expect_code(admin.batch_execute(&format!("DROP ROLE {owner}")), "2BP01");
        let dropper = if from_elsewhere { &mut elsewhere } else { &mut admin };
        dropper.batch_execute(&format!("DROP DATABASE {target}")).expect("drop database");
        admin.batch_execute(&format!("DROP ROLE {owner}")).expect("drop role");
    }
}

/// A new database is its creator's, not the owner's of an earlier one with its name.
#[test]
fn recreated_database_belongs_to_its_creator() {
    let db = TestDb::new();
    let mut admin = db.connect();
    let mut elsewhere = Client::connect(&dbname(db.conninfo(), "postgres"), NoTls).expect("postgres connection");
    let me: String = admin.query_one("SELECT current_user::text", &[]).expect("current user").get(0);
    let (owner, target) = (name("db_owner"), name("owned"));
    admin.batch_execute(&format!("CREATE ROLE {owner} CREATEDB")).expect("role");
    for from_elsewhere in [false, true] {
        admin.batch_execute(&format!("CREATE DATABASE {target}")).expect("create");
        admin.batch_execute(&format!("ALTER DATABASE {target} OWNER TO {owner}")).expect("owner");
        let dropper = if from_elsewhere { &mut elsewhere } else { &mut admin };
        dropper.batch_execute(&format!("DROP DATABASE {target}")).expect("drop database");
        admin.batch_execute(&format!("CREATE DATABASE {target}")).expect("create again");
        assert_eq!(owner_of(&mut admin, &target), me);
        admin.batch_execute(&format!("DROP DATABASE {target}")).expect("drop database");
    }
    admin.batch_execute(&format!("SET ROLE {owner}")).expect("set role");
    admin.batch_execute(&format!("CREATE DATABASE {target}")).expect("create as the role");
    admin.batch_execute("RESET ROLE").expect("reset role");
    assert_eq!(owner_of(&mut admin, &target), owner);
    admin.batch_execute(&format!("DROP DATABASE {target}")).expect("drop database");
    admin.batch_execute(&format!("DROP ROLE {owner}")).expect("drop role");
}

/// Creating, giving away and dropping a database records its owner, which leaves the DDL another
/// session has open alone.
#[test]
fn database_owner_changes_do_not_disturb_open_ddl() {
    let db = TestDb::new();
    let mut admin = db.connect();
    let mut creator = db.connect();
    let (owner, target) = (name("db_owner"), name("owned"));
    admin.batch_execute(&format!("CREATE ROLE {owner} CREATEDB; CREATE TABLE altered (i int)")).expect("setup");
    creator.batch_execute(&format!("SET ROLE {owner}")).expect("set role");
    let statements =
        [format!("CREATE DATABASE {target}"), format!("ALTER DATABASE {target} OWNER TO {owner}"), format!("DROP DATABASE {target}")];
    for (i, sql) in statements.iter().enumerate() {
        admin.batch_execute(&format!("BEGIN; CREATE TABLE made{i} (i int); ALTER TABLE altered ADD COLUMN c{i} int")).expect("open DDL");
        if sql.starts_with("ALTER") {
            // From the bootstrap superuser, so that the owner changes.
            creator.batch_execute(&format!("RESET ROLE; ALTER DATABASE {target} OWNER TO CURRENT_USER")).expect("take");
        }
        creator.batch_execute(sql).expect(sql);
        creator.batch_execute(&format!("SET ROLE {owner}")).expect("set role");
        admin.batch_execute("COMMIT").expect(sql);
        admin.batch_execute(&format!("SELECT c{i} FROM altered, made{i}")).expect("both changes are there");
        if !sql.starts_with("DROP") {
            assert_eq!(owner_of(&mut admin, &target), owner, "{sql}");
        }
    }
    admin.batch_execute(&format!("DROP ROLE {owner}")).expect("drop role");
}

/// The same for DDL that drops objects or changes grants and roles, whichever session commits first.
#[test]
fn database_owner_changes_do_not_disturb_open_drops() {
    let db = TestDb::new();
    let mut admin = db.connect();
    let mut creator = db.connect();
    let [owner, other, member, target] = ["db_owner", "other", "member", "owned"].map(name);
    let database: String = admin.query_one("SELECT current_database()::text", &[]).expect("database").get(0);
    admin.batch_execute(&format!("CREATE ROLE {owner} CREATEDB; CREATE ROLE {member}")).expect("roles");
    let statements = [
        "DROP TABLE t".to_owned(),
        "DROP VIEW v".to_owned(),
        "DROP FUNCTION f()".to_owned(),
        "DROP INDEX i".to_owned(),
        format!("DROP ROLE {other}"),
        format!("GRANT {other} TO {member}"),
        format!("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO {member}"),
        format!("GRANT CONNECT ON DATABASE {database} TO {member}"),
    ];
    for sql in &statements {
        admin
            .batch_execute(&format!(
                "CREATE TABLE t (i int); CREATE TABLE kept (i int); CREATE INDEX i ON kept (i); CREATE VIEW v AS SELECT 1 AS a;
                 CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE ROLE {other}"
            ))
            .expect("setup");
        creator.batch_execute(&format!("SET ROLE {owner}")).expect("set role");
        admin.batch_execute(&format!("BEGIN; {sql}")).expect(sql);
        creator.batch_execute(&format!("CREATE DATABASE {target}")).expect("create database");
        admin.batch_execute("COMMIT").expect(sql);
        assert_eq!(owner_of(&mut admin, &target), owner, "{sql}");
        // It took effect.
        if sql.starts_with("DROP") {
            assert!(admin.batch_execute(sql).is_err(), "{sql}");
        }
        // The other way round: the owner changes in the transaction that commits last.
        admin.batch_execute(&format!("ALTER DATABASE {target} OWNER TO CURRENT_USER")).expect("take");
        creator.batch_execute(&format!("RESET ROLE; BEGIN; ALTER DATABASE {target} OWNER TO {owner}")).expect("give");
        admin.batch_execute("DROP TABLE kept").expect("drop table");
        creator.batch_execute("COMMIT").expect("commit the owner");
        assert_eq!(owner_of(&mut admin, &target), owner, "{sql}");
        creator.batch_execute(&format!("DROP DATABASE {target}")).expect("drop database");
        admin
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS t; DROP VIEW IF EXISTS v; DROP FUNCTION IF EXISTS f(); DROP ROLE IF EXISTS {other}"
            ))
            .expect("cleanup");
    }
    admin.batch_execute(&format!("DROP OWNED BY {member}; DROP ROLE {member}; DROP ROLE {owner}")).expect("drop roles");
}
