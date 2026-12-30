//! The in-process API (`pgmem::Embedded`): simple-query semantics, text output and errors,
//! checked against the wire protocol (pgmem's, or real Postgres with `PGMEM_TEST_DSN`).

use crate::support::{TestDb, sqlstate};
use pgmem::{Embedded, SqlValue};
use postgres::{Client, SimpleQueryMessage};

type Rows = Vec<Vec<Option<String>>>;

/// A simple Query over the wire: each statement's rows, or the error's SQLSTATE.
fn wire(c: &mut Client, sql: &str) -> Result<Vec<Rows>, String> {
    let msgs = c.simple_query(sql).map_err(|e| sqlstate(&e))?;
    let mut out = Vec::new();
    let mut rows = Vec::new();
    for m in msgs {
        match m {
            SimpleQueryMessage::Row(r) => rows.push((0..r.len()).map(|i| r.get(i).map(str::to_owned)).collect()),
            SimpleQueryMessage::CommandComplete(_) => out.push(std::mem::take(&mut rows)),
            _ => {}
        }
    }
    Ok(out)
}

/// The same through `execute_batch`: each statement's rows, or the first error's SQLSTATE.
fn embedded(s: &mut pgmem::EmbeddedSession, sql: &str) -> Result<Vec<Rows>, String> {
    s.execute_batch(sql).into_iter().map(|r| r.map(|o| o.rows).map_err(|e| e.code().to_owned())).collect()
}

/// Runs each script on a fresh wire database and a fresh embedded one; every result matches.
#[track_caller]
fn same_as_wire(scripts: &[&str]) {
    let db = TestDb::new();
    let mut c = db.connect();
    let e = Embedded::new();
    let mut s = e.session();
    for sql in scripts {
        assert_eq!(embedded(&mut s, sql), wire(&mut c, sql), "script: {sql}");
    }
}

#[test]
fn implicit_block_rolls_back_on_error_like_wire() {
    same_as_wire(&[
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1); SELECT 1/0",
        // The whole batch was one transaction: the table is gone.
        "SELECT * FROM t",
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1), (2)",
        "INSERT INTO t VALUES (3); INSERT INTO t VALUES ('x'); INSERT INTO t VALUES (4)",
        "SELECT a FROM t ORDER BY a",
    ]);
}

#[test]
fn multiple_statements_return_each_result_like_wire() {
    same_as_wire(&[
        "CREATE TABLE t (id serial PRIMARY KEY, name text, born date)",
        "INSERT INTO t (name, born) VALUES ('a', '2024-01-02'), (NULL, NULL) RETURNING id, name, born; \
         SELECT count(*) FROM t; SET DateStyle = 'SQL, DMY'; SELECT born FROM t ORDER BY id",
        "SELECT true, 1.50::numeric(4,2), ARRAY[1,NULL,3], '{\"b\": 1, \"a\": [2]}'::jsonb, interval '1 day 2 hours'",
        "SET TimeZone = 'America/New_York'; SELECT timestamptz '2024-07-01 12:00:00+00'",
    ]);
}

#[test]
fn explicit_transactions_in_batches_like_wire() {
    same_as_wire(&[
        "CREATE TABLE t (a int)",
        // An explicit block inside the string survives the batch's error...
        "BEGIN; INSERT INTO t VALUES (1); SELECT 1/0",
        "SELECT 1",
        "ROLLBACK",
        // ...and COMMIT inside the string commits what came before it.
        "INSERT INTO t VALUES (2); COMMIT; INSERT INTO t VALUES (3); SELECT 1/0",
        "SELECT a FROM t ORDER BY a",
    ]);
}

#[test]
fn transaction_status_follows_blocks() {
    let e = Embedded::new();
    let mut s = e.session();
    assert_eq!(s.transaction_status(), 'I');
    s.query("BEGIN").expect("begin");
    assert_eq!(s.transaction_status(), 'T');
    let err = s.query("SELECT 1/0").expect_err("division by zero");
    assert_eq!(err.code(), "22012");
    assert_eq!(s.transaction_status(), 'E');
    assert_eq!(s.query("SELECT 1").expect_err("aborted").code(), "25P02");
    s.query("ROLLBACK").expect("rollback");
    assert_eq!(s.transaction_status(), 'I');
}

#[test]
fn errors_carry_sqlstate_message_detail_and_fields() {
    let e = Embedded::new();
    let mut s = e.session();
    s.query("CREATE TABLE users (id int PRIMARY KEY)").expect("create");
    let results = s.execute_batch("INSERT INTO users VALUES (1); INSERT INTO users VALUES (1); SELECT 1");
    assert_eq!(results.len(), 2, "execution stops at the first error: {results:?}");
    assert_eq!(results[0].as_ref().expect("first insert").tag, "INSERT 0 1");
    let err = results[1].clone().expect_err("duplicate key");
    assert_eq!(err.code(), "23505");
    assert_eq!(err.message(), "duplicate key value violates unique constraint \"users_pkey\"");
    assert_eq!(err.detail(), Some("Key (id)=(1) already exists."));
    assert_eq!(err.table(), Some("users"));
    assert_eq!(err.constraint(), Some("users_pkey"));
    assert_eq!(s.query("SELECT count(*) FROM users").expect("count").rows, vec![vec![Some("0".to_owned())]]);

    let err = s.query("SELECT * FROM missing").expect_err("undefined table");
    assert_eq!((err.code(), err.message()), ("42P01", "relation \"missing\" does not exist"));
    let err = s.query("SELECT nosuchfn(1)").expect_err("undefined function");
    assert_eq!(err.code(), "42883");
    assert!(err.hint().is_some(), "{err:?}");
}

#[test]
fn syntax_error_rejects_the_whole_string() {
    let e = Embedded::new();
    let mut s = e.session();
    let results = s.execute_batch("CREATE TABLE t (a int); SELEC 1");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].clone().expect_err("syntax error").code(), "42601");
    assert_eq!(s.query("SELECT * FROM t").expect_err("never created").code(), "42P01");
}

#[test]
fn outcome_describes_columns_tags_and_notices() {
    let e = Embedded::new();
    let mut s = e.session();
    s.query("CREATE DOMAIN posint AS int4 CHECK (VALUE > 0); CREATE TABLE t (id posint, price numeric(8,2), tags text[])").expect("ddl");
    let out = s.query("INSERT INTO t VALUES (1, 2.5, '{a,b}') RETURNING *").expect("insert");
    assert_eq!(out.tag, "INSERT 0 1");
    let cols: Vec<_> = out.columns.iter().map(|c| (c.name.as_str(), c.type_oid, c.type_name.as_str(), c.typmod, c.attnum)).collect();
    // A domain column is described by its base type, as by printtup.
    assert_eq!(cols, vec![("id", 23, "integer", -1, 1), ("price", 1700, "numeric", 524_294, 2), ("tags", 1009, "text[]", -1, 3)]);
    assert_eq!(out.rows, vec![vec![Some("1".into()), Some("2.50".into()), Some("{a,b}".into())]]);

    let out = s.query("DROP TABLE IF EXISTS nothing_here").expect("drop");
    assert_eq!(out.tag, "DROP TABLE");
    assert!(out.columns.is_empty());
    assert_eq!(out.notices.len(), 1, "{out:?}");
    assert_eq!(out.notices[0].severity, "NOTICE");
    assert_eq!(out.notices[0].message, "table \"nothing_here\" does not exist, skipping");

    let empty = s.query("").expect("empty");
    assert!(empty.empty && empty.tag.is_empty() && empty.rows.is_empty(), "{empty:?}");
    assert_eq!(s.setting("DateStyle"), Some("ISO, MDY"));
}

#[test]
fn notices_of_the_commit_are_the_last_outcomes() {
    let e = Embedded::new();
    let mut s = e.session();
    for sql in [
        "CREATE TABLE t (id int)",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'at commit'; PERFORM 1 / NEW.id; RETURN NULL; END $$",
        "CREATE CONSTRAINT TRIGGER c AFTER INSERT ON t INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION f()",
    ] {
        s.query(sql).expect("setup");
    }
    let results = s.execute_batch("INSERT INTO t VALUES (1); SELECT 1");
    let notices: Vec<_> = results.iter().map(|r| r.as_ref().expect("runs").notices.len()).collect();
    assert_eq!(notices, [0, 1]);
    let results = s.execute_batch("INSERT INTO t VALUES (0); SELECT 1");
    let err = results.last().expect("results").as_ref().expect_err("division by zero");
    assert_eq!((err.code(), err.notices().len()), ("22012", 1));
}

#[test]
fn error_outcome_carries_notices_emitted_before_it() {
    let e = Embedded::new();
    let mut s = e.session();
    s.query("CREATE TABLE q (a int, CONSTRAINT k CHECK (a > 0))").expect("setup");
    let err = s.query("CREATE TABLE m (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (q)").expect_err("conflict");
    assert_eq!(err.code(), "42P17");
    assert_eq!(err.message(), "constraint \"k\" conflicts with inherited constraint on relation \"m\"");
    assert_eq!(err.notices().len(), 1, "{err:?}");
    assert_eq!(err.notices()[0].severity, "NOTICE");
    assert_eq!(err.notices()[0].code, "00000");
    assert_eq!(err.notices()[0].message, "merging column \"a\" with inherited definition");

    // CREATE SCHEMA elements run before the statement returns; the notice is not lost.
    s.query("CREATE TABLE public.qq (a int, CONSTRAINT kk CHECK (a > 0))").expect("qq");
    let err = s
        .query("CREATE SCHEMA s CREATE TABLE m (a int, CONSTRAINT kk CHECK (a > 0) NO INHERIT) INHERITS (public.qq)")
        .expect_err("schema element conflict");
    assert_eq!(err.code(), "42P17");
    assert_eq!(err.notices().len(), 1, "{err:?}");
    assert_eq!(err.notices()[0].message, "merging column \"a\" with inherited definition");

    // Two notices before the error.
    s.query("CREATE TABLE mp (a int, b int, CONSTRAINT k CHECK (a > 0))").expect("mp");
    let err =
        s.query("CREATE TABLE m2 (b int, a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (mp)").expect_err("constraint conflict");
    assert_eq!(err.code(), "42P17");
    assert_eq!(err.notices().len(), 2, "{err:?}");
    assert!(err.notices()[0].message.starts_with("moving and merging column \"b\""));
    assert!(err.notices()[1].message.starts_with("moving and merging column \"a\""));

    // Savepoint/transaction: notice before error, rollback to savepoint keeps the session usable.
    s.query("BEGIN").expect("begin");
    s.query("SAVEPOINT sp").expect("savepoint");
    let err = s.query("CREATE TABLE m3 (a int, CONSTRAINT k CHECK (a > 0) NO INHERIT) INHERITS (q)").expect_err("conflict");
    assert_eq!(err.code(), "42P17");
    assert_eq!(err.notices().len(), 1, "{err:?}");
    assert_eq!(err.notices()[0].message, "merging column \"a\" with inherited definition");
    assert_eq!(s.transaction_status(), 'E');
    s.query("ROLLBACK TO SAVEPOINT sp").expect("rollback to savepoint");
    assert_eq!(s.transaction_status(), 'T');
    s.query("COMMIT").expect("commit");
}

#[test]
fn copy_to_stdout_returns_data_and_copy_from_stdin_fails() {
    let e = Embedded::new();
    let mut s = e.session();
    s.query("CREATE TABLE t (a int, b text); INSERT INTO t VALUES (1, 'x'), (2, NULL)").expect("setup");
    let out = s.query("COPY t TO STDOUT").expect("copy out");
    assert_eq!(out.tag, "COPY 2");
    assert_eq!(out.copy_data.as_deref(), Some(&b"1\tx\n2\t\\N\n"[..]));
    let err = s.query("COPY t FROM STDIN").expect_err("no stdin");
    assert_eq!(err.code(), "57014");
    assert_eq!(s.transaction_status(), 'I');
}

#[test]
fn sessions_are_independent_and_share_committed_data() {
    let e = Embedded::new();
    let mut a = e.session();
    let mut b = e.session();
    a.query("CREATE TABLE t (a int); CREATE TEMP TABLE mine (x int); SET search_path = pg_catalog").expect("a");
    assert_eq!(b.query("SHOW search_path").expect("show").rows, vec![vec![Some("\"$user\", public".into())]]);
    assert_eq!(b.query("SELECT * FROM mine").expect_err("temp tables are per session").code(), "42P01");
    a.query("BEGIN; INSERT INTO public.t VALUES (1)").expect("insert");
    assert_eq!(b.query("SELECT count(*) FROM t").expect("count").rows, vec![vec![Some("0".into())]]);
    a.query("COMMIT").expect("commit");
    assert_eq!(b.query("SELECT count(*) FROM t").expect("count").rows, vec![vec![Some("1".into())]]);
    let pids = (a.query("SELECT pg_backend_pid()").expect("pid").rows, b.query("SELECT pg_backend_pid()").expect("pid").rows);
    assert_ne!(pids.0, pids.1);
}

/// Embedded sessions start like connections: `ALTER ROLE` / `ALTER DATABASE ... SET`, then the
/// startup parameters given to `session_with_params`, are their session defaults.
#[test]
fn embedded_sessions_take_startup_parameters_and_stored_settings() {
    let e = Embedded::new();
    e.session().query("ALTER DATABASE pgmem SET search_path = db_s, public; ALTER ROLE pgmem SET work_mem = '3MB'").expect("alter");
    let show = |s: &mut pgmem::EmbeddedSession| {
        s.query("SELECT current_setting('search_path') || ' ' || current_setting('work_mem')").expect("show").rows
    };
    assert_eq!(show(&mut e.session()), vec![vec![Some("db_s, public 3MB".into())]]);
    let mut s = e.session_with_params(&[("options", "-c work_mem=2MB"), ("search_path", "opt")]).expect("params");
    assert_eq!(show(&mut s), vec![vec![Some("opt 2MB".into())]]);
    s.query("SET search_path = public; RESET search_path").expect("reset");
    assert_eq!(show(&mut s), vec![vec![Some("opt 2MB".into())]]);
    let err = e.session_with_params(&[("options", "-c nosuch=1")]).expect_err("unknown parameter");
    assert_eq!((err.code(), err.message()), ("42704", "unrecognized configuration parameter \"nosuch\""));
}

#[test]
fn server_and_embedded_share_one_database() {
    let db = TestDb::new();
    let Some(server) = db.server() else { return };
    let mut c = db.connect();
    c.batch_execute("CREATE TABLE t (a int); INSERT INTO t VALUES (7)").expect("setup");
    let mut s = server.embedded().session();
    assert_eq!(s.query("SELECT a FROM t").expect("select").rows, vec![vec![Some("7".into())]]);
    s.query("INSERT INTO t VALUES (8)").expect("insert");
    let n: i64 = c.query_one("SELECT count(*) FROM t", &[]).expect("count").get(0);
    assert_eq!(n, 2);

    // A server can also be started on an embedded database.
    let e = Embedded::new();
    e.session().query("CREATE TABLE u (b text); INSERT INTO u VALUES ('hi')").expect("setup");
    let served = pgmem::Server::builder().start_on(&e).expect("start");
    let mut c = Client::connect(&served.conninfo(), postgres::NoTls).expect("connect");
    let b: String = c.query_one("SELECT b FROM u", &[]).expect("select").get(0);
    assert_eq!(b, "hi");
}

#[test]
fn to_pg_text_renders_values_like_postgres() {
    let cases: Vec<(SqlValue, Option<&str>)> = vec![
        (SqlValue::Null, None),
        (SqlValue::Bool(true), Some("t")),
        (SqlValue::Int8(-42), Some("-42")),
        (SqlValue::Float8(0.1), Some("0.1")),
        (SqlValue::Text("a b".into()), Some("a b")),
        (SqlValue::Bytea(vec![0xde, 0xad]), Some("\\xdead")),
        (SqlValue::Date(0), Some("2000-01-01")),
        (SqlValue::Timestamptz(0), Some("2000-01-01 00:00:00+00")),
        (SqlValue::Array(vec![SqlValue::Text("a".into()), SqlValue::Null, SqlValue::Text("b c".into())]), Some("{a,NULL,\"b c\"}")),
    ];
    for (v, want) in cases {
        assert_eq!(pgmem::to_pg_text(&v).expect("encode").as_deref(), want, "{v:?}");
    }
}

/// One row, one column, as text.
fn one(s: &mut pgmem::EmbeddedSession, sql: &str) -> Option<String> {
    let rows = s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    assert_eq!(rows.len(), 1, "{sql}: {rows:?}");
    rows[0][0].clone()
}

/// A session's statements run on threads the sessions share; its state stays the same whichever thread
/// calls it next.
#[test]
fn a_session_keeps_its_state_across_calling_threads() {
    let e = Embedded::new();
    let mut s = e.session();
    s.execute_batch("set search_path = public; create temp table tt (x int); prepare p as select count(*) from tt; begin");
    assert_eq!(s.transaction_status(), 'T');
    let mut s = std::thread::spawn(move || {
        s.query("insert into tt values (1), (2)").expect("insert");
        s.query("set application_name = 'moved'").expect("set");
        s
    })
    .join()
    .expect("thread");
    assert_eq!(s.transaction_status(), 'T');
    assert_eq!(s.setting("application_name"), Some("moved"));
    assert_eq!(one(&mut s, "execute p").as_deref(), Some("2"));
    s.query("commit").expect("commit");
    assert_eq!(s.transaction_status(), 'I');
}

/// Dropping a session ends it at once, on whatever thread drops it: its temporary objects and
/// its `pg_stat_activity` row are gone when `drop` returns.
#[test]
fn dropping_a_session_ends_it_before_drop_returns() {
    let e = Embedded::new();
    let mut watcher = e.session();
    let sessions = |w: &mut pgmem::EmbeddedSession| one(w, "select count(*) from pg_stat_activity where backend_type = 'client backend'");
    let before = sessions(&mut watcher);
    let mut s = e.session();
    s.query("create temp table gone (x int); begin; create table never (x int)").expect("setup");
    assert_ne!(sessions(&mut watcher), before);
    std::thread::spawn(move || drop(s)).join().expect("drop");
    assert_eq!(sessions(&mut watcher), before);
    assert_eq!(one(&mut watcher, "select count(*) from pg_class where relname in ('gone', 'never')").as_deref(), Some("0"));
}

/// #731: the end of a session waits for the lock on a table that uses a temporary sequence, but the thread that ends
/// it can be the one that has the lock. PostgreSQL has no embedded sessions.
#[test]
fn a_session_ends_on_the_thread_that_has_a_lock_it_needs() {
    let e = Embedded::new();
    let (mut a, mut b) = (e.session(), e.session());
    a.query("CREATE TEMP SEQUENCE q; CREATE TABLE p (id int DEFAULT nextval('q'), x int)").expect("p");
    b.query("BEGIN; LOCK TABLE p").expect("lock");
    drop(a);
    assert_eq!(b.query("SELECT count(*) FROM pg_class WHERE relname = 'q'").expect("q").rows, vec![vec![Some("0".into())]]);
    // The default that calls `q` went with it.
    assert_eq!(one(&mut b, "SELECT count(*) FROM pg_attrdef WHERE adrelid = 'p'::regclass").as_deref(), Some("0"));
    b.query("COMMIT").expect("commit");
}

/// `pg_cancel_backend` from another session ends a session's lock wait with 57014, and the
/// session serves the next statement.
#[test]
fn pg_cancel_backend_ends_an_embedded_lock_wait() {
    let e = Embedded::new();
    let mut holder = e.session();
    holder.query("create table t (x int)").expect("create");
    holder.query("begin; lock table t in access exclusive mode").expect("holder");
    let mut waiter = e.session();
    let pid = one(&mut waiter, "select pg_backend_pid()").expect("pid");
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let r = waiter.query("select count(*) from t").map(|o| o.rows).map_err(|e| e.code().to_owned());
        tx.send(r).expect("send");
        waiter
    });
    let mut observer = e.session();
    let start = std::time::Instant::now();
    while one(&mut observer, &format!("select count(*) from pg_locks where pid = {pid} and not granted")).as_deref() != Some("1") {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "the waiter never waited");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(one(&mut observer, &format!("select pg_cancel_backend({pid})")).as_deref(), Some("t"));
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the wait ends"), Err("57014".to_owned()));
    let mut waiter = handle.join().expect("waiter");
    holder.query("rollback").expect("rollback");
    assert_eq!(one(&mut waiter, "select count(*) from t").as_deref(), Some("0"));
}

/// The threads statements run on belong to the process, not to a session (#426): each open session
/// had one, with 96 MiB of address space.
#[test]
#[cfg(target_os = "linux")]
fn regression_open_sessions_hold_no_threads() {
    let e = Embedded::new();
    let sessions: Vec<_> = (0..500)
        .map(|_| {
            let mut s = e.session();
            assert_eq!(one(&mut s, "select 1").as_deref(), Some("1"));
            s
        })
        .collect();
    let threads = std::fs::read_dir("/proc/self/task")
        .expect("threads")
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim() == "pgmem-session")
        .count();
    // Other tests of this process may run statements now.
    assert!((1..250).contains(&threads), "{} sessions, {threads} threads", sessions.len());
}
