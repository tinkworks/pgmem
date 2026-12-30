//! `Embedded::refuse_file_access`: no SQL reads or writes a file of the host. An option of pgmem's
//! own, so nothing here runs on PostgreSQL.

use pgmem::{Embedded, EmbeddedSession, Server};
use postgres::{Client, NoTls};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// A directory of the test's own with `in.csv` in it, removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(test: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("pgmem-file-access-{}-{test}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the directory");
        std::fs::write(dir.join("in.csv"), "7\n").expect("write in.csv");
        Dir(dir)
    }

    fn input(&self) -> String {
        path(&self.0.join("in.csv"))
    }

    fn output(&self) -> String {
        path(&self.0.join("out.csv"))
    }

    /// Only `in.csv` is there, as it was.
    #[track_caller]
    fn untouched(&self) {
        let names: Vec<_> = std::fs::read_dir(&self.0).expect("list").map(|e| e.expect("entry").file_name()).collect();
        assert_eq!(names, ["in.csv"]);
        assert_eq!(std::fs::read_to_string(self.0.join("in.csv")).expect("read in.csv"), "7\n");
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path(p: &Path) -> String {
    p.to_str().expect("a UTF-8 path").to_owned()
}

fn refusing() -> Embedded {
    let db = Embedded::new();
    db.session().query("CREATE TABLE t (a int)").expect("create");
    db.refuse_file_access();
    db
}

#[track_caller]
fn refused(s: &mut EmbeddedSession, sql: &str) {
    let e = s.query(sql).expect_err(sql);
    assert_eq!(e.code(), "42501", "{sql}: {e}");
    assert!(e.message().starts_with("permission denied to COPY "), "{sql}: {e}");
    assert!(e.detail().is_some_and(|d| d.contains("for every role")), "{sql}: {:?}", e.detail());
}

/// Both directions fail, whether or not the file exists.
#[track_caller]
fn both_refused(s: &mut EmbeddedSession, dir: &Dir) {
    refused(s, &format!("COPY (SELECT 1) TO '{}'", dir.output()));
    refused(s, &format!("COPY t TO '{}'", dir.input()));
    refused(s, &format!("COPY t FROM '{}'", dir.input()));
    // The same error for a missing file: it doesn't tell which files exist.
    refused(s, &format!("COPY t FROM '{}'", dir.output()));
    dir.untouched();
}

#[test]
fn files_are_open_by_default() {
    let dir = Dir::new("default");
    let mut s = Embedded::new().session();
    s.query(&format!("CREATE TABLE t (a int); COPY t FROM '{}'; COPY t TO '{}'", dir.input(), dir.output())).expect("copy");
    assert_eq!(std::fs::read_to_string(dir.output()).expect("read"), "7\n");
}

#[test]
fn refused_for_every_role_and_no_sql_turns_it_off() {
    let dir = Dir::new("roles");
    let db = refusing();
    let mut s = db.session();
    both_refused(&mut s, &dir);
    s.query(
        "CREATE ROLE files; GRANT pg_read_server_files, pg_write_server_files TO files; GRANT ALL ON t TO files; \
         CREATE ROLE boss SUPERUSER",
    )
    .expect("roles");
    for role in ["files", "boss"] {
        s.query(&format!("SET ROLE {role}")).expect("set role");
        both_refused(&mut s, &dir);
        s.query("RESET ROLE").expect("reset role");
    }
    s.query("RESET ALL; DISCARD ALL").err();
    both_refused(&mut s, &dir);
    assert_eq!(s.query("SELECT count(*) FROM t").expect("count").rows, [[Some("0".to_owned())]]);
}

/// pgmem runs no COPY inside a function yet (`0A000`). Once it does, the refusal must hold there too.
#[track_caller]
fn fails_inside(s: &mut EmbeddedSession, sql: &str) {
    let e = s.query(sql).expect_err(sql);
    assert!(["42501", "0A000"].contains(&e.code()), "{sql}: {e}");
}

#[test]
fn refused_in_functions_and_do_blocks() {
    let dir = Dir::new("functions");
    let mut s = refusing().session();
    let to = format!("COPY (SELECT 1) TO '{}'", dir.output());
    let from = format!("COPY t FROM '{}'", dir.input());
    for (i, copy) in [&to, &from].into_iter().enumerate() {
        let quoted = copy.replace('\'', "''");
        s.query(&format!(
            "CREATE FUNCTION static{i}() RETURNS void LANGUAGE plpgsql AS $$ BEGIN {copy}; END $$; \
             CREATE FUNCTION dynamic{i}() RETURNS void LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN EXECUTE '{quoted}'; END $$; \
             CREATE FUNCTION plain{i}() RETURNS void LANGUAGE sql AS $$ {copy} $$"
        ))
        .expect("create functions");
        for f in ["static", "dynamic", "plain"] {
            fails_inside(&mut s, &format!("SELECT {f}{i}()"));
        }
        fails_inside(&mut s, &format!("DO $$ BEGIN {copy}; END $$"));
    }
    dir.untouched();
}

#[test]
fn refused_as_a_prepared_statement_over_the_wire() {
    let dir = Dir::new("prepared");
    let server = Server::builder().start_on(&refusing()).expect("start");
    let mut c = Client::connect(&server.conninfo(), NoTls).expect("connect");
    for sql in [format!("COPY t TO '{}'", dir.output()), format!("COPY t FROM '{}'", dir.input())] {
        let e = c.prepare(&sql).and_then(|stmt| c.execute(&stmt, &[])).expect_err("prepared");
        assert_eq!(e.code().map(|c| c.code()), Some("42501"), "{sql}: {e}");
    }
    dir.untouched();
    // The client's own data still goes both ways.
    let mut w = c.copy_in("COPY t FROM STDIN").expect("copy in");
    w.write_all(b"1\n2\n").expect("write");
    assert_eq!(w.finish().expect("finish"), 2);
    let mut out = String::new();
    c.copy_out("COPY t TO STDOUT").expect("copy out").read_to_string(&mut out).expect("read");
    assert_eq!(out, "1\n2\n");
}

#[test]
fn holds_for_open_sessions_forks_and_other_databases() {
    let dir = Dir::new("scope");
    let db = Embedded::new();
    let mut open = db.session();
    open.query("CREATE TABLE t (a int); CREATE TABLE u (a int)").expect("create");
    let before = db.fork();
    let server = Server::builder().start_on(&db).expect("start");
    db.refuse_file_access();
    both_refused(&mut open, &dir);
    both_refused(&mut db.fork().session(), &dir);
    let fork = server.fork().expect("fork");
    both_refused(&mut fork.embedded().session(), &dir);

    open.query("CREATE DATABASE fresh").expect("create database");
    open.query("CREATE DATABASE copied TEMPLATE pgmem").expect("create database from a template");
    // `postgres` was there before the call.
    for name in ["postgres", "fresh", "copied"] {
        let conninfo = server.conninfo().replace("dbname=pgmem", &format!("dbname={name}"));
        let mut c = Client::connect(&conninfo, NoTls).expect("connect");
        let e = c.batch_execute(&format!("COPY (SELECT 1) TO '{}'", dir.output())).expect_err(name);
        assert_eq!(e.code().map(|c| c.code()), Some("42501"), "{name}: {e}");
    }
    dir.untouched();

    // A fork from before the call is a database of its own.
    before.session().query(&format!("COPY t FROM '{}'", dir.input())).expect("the earlier fork still reads");
}
