//! Every way to hold a row against every way to ask for it: which waits, and what the other gets
//! when the holder commits or rolls back. What is expected follows from PostgreSQL's table of
//! conflicting row-level locks and from `heap_lock_tuple`: FOR KEY SHARE is not in the way of an
//! update that keeps the row's key, nor is that update in its way once it has committed.

use crate::support::{TestDb, setup, sqlstate};
use postgres::Client;
use std::sync::mpsc::channel;
use std::time::Duration;

/// Its name, what it runs, the strength of its lock (KEY SHARE 0 to UPDATE 3), and what it leaves: 0 the row as it was, 1 an
/// update that keeps the key, 2 one that changes it, 3 a delete.
const HOLDERS: [(&str, &str, u8, u8); 7] = [
    ("KEY SHARE", "SELECT 1 FROM p WHERE id = 2 FOR KEY SHARE", 0, 0),
    ("SHARE", "SELECT 1 FROM p WHERE id = 2 FOR SHARE", 1, 0),
    ("NO KEY UPDATE", "SELECT 1 FROM p WHERE id = 2 FOR NO KEY UPDATE", 2, 0),
    ("UPDATE", "SELECT 1 FROM p WHERE id = 2 FOR UPDATE", 3, 0),
    ("update v", "UPDATE p SET v = 21 WHERE id = 2", 2, 1),
    ("update id", "UPDATE p SET id = 9 WHERE id = 2", 3, 2),
    ("delete", "DELETE FROM p WHERE id = 2", 3, 3),
];
/// Its name, what it runs for row 2 and for both rows, and the strength of its lock.
const REQUESTERS: [(&str, &str, &str, u8); 8] = [
    ("KEY SHARE", "SELECT v FROM p WHERE id = 2 FOR KEY SHARE", "SELECT v FROM p FOR KEY SHARE", 0),
    ("SHARE", "SELECT v FROM p WHERE id = 2 FOR SHARE", "SELECT v FROM p FOR SHARE", 1),
    ("NO KEY UPDATE", "SELECT v FROM p WHERE id = 2 FOR NO KEY UPDATE", "SELECT v FROM p FOR NO KEY UPDATE", 2),
    ("UPDATE", "SELECT v FROM p WHERE id = 2 FOR UPDATE", "SELECT v FROM p FOR UPDATE", 3),
    ("update v", "UPDATE p SET v = v + 100 WHERE id = 2 RETURNING v", "UPDATE p SET v = v + 100 RETURNING v", 2),
    ("update id", "UPDATE p SET id = id + 50 WHERE id = 2 RETURNING v", "UPDATE p SET id = id + 50 RETURNING v", 3),
    ("delete", "DELETE FROM p WHERE id = 2 RETURNING v", "DELETE FROM p RETURNING v", 3),
    ("fk insert", "INSERT INTO c VALUES (2) RETURNING pid", "INSERT INTO c VALUES (1), (2) RETURNING pid", 0),
];

/// PostgreSQL's "Conflicting Row-Level Locks".
fn conflicts(a: u8, b: u8) -> bool {
    matches!((a.max(b), a.min(b)), (3, _) | (2, 1) | (2, 2))
}

/// Runs `sql` in a thread: whether it waited before `end` ran, and its outcome.
fn run(db: &TestDb, mut c: Client, sql: &str, end: impl FnOnce()) -> (bool, String) {
    let pid: i32 = c.query_one("SELECT pg_backend_pid()", &[]).expect("pid").get(0);
    let (tx, rx) = channel();
    let sql = sql.to_owned();
    std::thread::spawn(move || {
        let r = c.query(&sql, &[]).map(|rows| rows.iter().map(|r| r.get::<_, i32>(0)).collect::<Vec<_>>());
        tx.send((r.map_err(|e| sqlstate(&e)), c)).ok();
    });
    let mut o = db.connect();
    let mut early = None;
    let waited = loop {
        if let Ok(r) = rx.recv_timeout(Duration::from_millis(5)) {
            early = Some(r);
            break false;
        }
        let n: i64 = o.query_one("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted", &[&pid]).expect("locks").get(0);
        if n > 0 {
            break true;
        }
    };
    end();
    let (r, mut c) = early.unwrap_or_else(|| rx.recv_timeout(Duration::from_secs(10)).expect("finishes"));
    // Its transaction, if it is in one, must not hold up the next case.
    c.batch_execute("ROLLBACK").expect("rollback");
    (waited, r.map_or_else(|e| e, |v| format!("{v:?}")))
}
/// Tables `p` (rows 1 and 2) and `c`, which references it.
fn schema(c: &mut Client) {
    c.batch_execute("CREATE TABLE p (id int PRIMARY KEY, v int); CREATE TABLE c (pid int REFERENCES p); CREATE TABLE log (n int)")
        .expect("schema");
}

fn reset(c: &mut Client) {
    c.batch_execute("DROP FUNCTION IF EXISTS f(); TRUNCATE c, p, log; INSERT INTO p VALUES (1, 10), (2, 20)").expect("reset");
}

/// The value a requester returns when it works on a row whose v is `v`.
fn value(req: &str, v: i32) -> i32 {
    match req {
        "update v" => v + 100,
        "fk insert" => 2,
        _ => v,
    }
}

#[test]
fn every_row_lock_against_every_other() {
    let (db, mut a) = setup();
    schema(&mut a);
    let mut wrong = Vec::new();
    // Whether the requester waited, and its result.
    let mut check = |case: String, got: (bool, String), want: (bool, String)| {
        if got != want {
            wrong.push(format!("{case}: {got:?}, not {want:?}"));
        }
    };
    for level in ["READ COMMITTED", "REPEATABLE READ"] {
        let rr = level != "READ COMMITTED";
        for (h, hsql, hs, left) in HOLDERS {
            for (r, one, both, rs) in REQUESTERS {
                let fk = r == "fk insert";
                // The version the requester's snapshot shows was replaced and that is committed.
                let after = |rr: bool| match left {
                    0 => format!("[{}]", value(r, 20)),
                    1 if rs == 0 => format!("[{}]", value(r, 20)),
                    _ if rr => "40001".into(),
                    1 => format!("[{}]", value(r, 21)),
                    _ if fk => "23503".into(),
                    _ => "[]".into(),
                };
                // (a) the holder is open when the requester starts.
                for end in ["COMMIT", "ROLLBACK"] {
                    reset(&mut a);
                    a.batch_execute("BEGIN").expect("begin");
                    a.batch_execute(hsql).expect(hsql);
                    let mut b = db.connect();
                    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}")).expect("begin");
                    let got = run(&db, b, one, || a.batch_execute(end).expect(end));
                    let want = if end == "COMMIT" { after(rr) } else { format!("[{}]", value(r, 20)) };
                    check(format!("{level} open/{end} holder {h}, requester {r}"), got, (conflicts(hs, rs), want));
                }
                // (b) the holder commits after the requester's snapshot, before its statement.
                if rr {
                    reset(&mut a);
                    let mut b = db.connect();
                    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; SELECT count(*) FROM p")).expect("begin");
                    a.batch_execute(hsql).expect(hsql);
                    check(format!("{level} before-snapshot holder {h}, requester {r}"), run(&db, b, one, || ()), (false, after(true)));
                }
                // (c) the statement waits at row 1; row 2 changes and commits meanwhile.
                for function in [false, true] {
                    if rr || (function && !both.starts_with("SELECT")) && !fk {
                        continue;
                    }
                    reset(&mut a);
                    let sql = if function {
                        let body = if fk { both.replace(" RETURNING pid", "") } else { format!("RETURN QUERY {both}") };
                        a.batch_execute(&format!(
                            "CREATE FUNCTION f() RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (1); {body}; END $$"
                        ))
                        .expect("function");
                        "SELECT * FROM f()"
                    } else {
                        both
                    };
                    let mut x = db.connect();
                    x.batch_execute("BEGIN; SELECT 1 FROM p WHERE id = 1 FOR UPDATE").expect("block");
                    let got = run(&db, db.connect(), sql, || {
                        a.batch_execute(hsql).expect(hsql);
                        x.batch_execute("COMMIT").expect("commit");
                    });
                    let first = if fk { 1 } else { value(r, 10) };
                    let want = match left {
                        2 | 3 if fk => "23503".into(),
                        _ if function && fk => "[]".into(),
                        3 => format!("[{first}]"),
                        1 if rs != 0 => format!("[{first}, {}]", value(r, 21)),
                        _ => format!("[{first}, {}]", value(r, 20)),
                    };
                    let place = if function { "in a function that wrote" } else { "statement" };
                    check(format!("{level} mid-{place} holder {h}, requester {r}"), got, (true, want));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
