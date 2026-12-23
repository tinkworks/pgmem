//! Constraint checks against rows other transactions are writing (#458): schedules of several
//! sessions, compared step by step with PostgreSQL 18.
//!
//! `constraint_waits.txt` holds the schedules and what each step did. A line `a: SQL` runs SQL
//! on session `a`; the `>` lines after it are the results: what `a` returned, or `a waits` for
//! another transaction, and which waiting sessions the step let go on. `a...` waits for `a` to
//! return by itself (a timeout, a deadlock). The results are recorded from PostgreSQL, never
//! written by hand: `PGMEM_RECORD=1` with `PGMEM_TEST_DSN` set rewrites them.
//!
//! A line `sleep MS` lets time pass, for limits that apply to each wait. No other step sleeps for a fixed time: a session has returned, or `pg_locks` shows it waiting.

use crate::support::{TestDb, message, sqlstate};
use postgres::{Client, SimpleQueryMessage};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const SCHEDULES: &str = include_str!("constraint_waits.txt");
/// A generous cap on how long a step takes to return or to wait.
const SETTLED: Duration = Duration::from_secs(20);

/// A connection in its own thread, running one statement batch at a time.
struct Session {
    pid: i32,
    sql: Sender<String>,
    done: Receiver<String>,
    running: bool,
}

impl Session {
    fn start(db: &TestDb) -> Session {
        let mut c = db.connect();
        // Only a session its schedule gives a shorter timeout looks for a deadlock.
        c.batch_execute("SET deadlock_timeout = '60s'").expect("deadlock_timeout");
        let pid = c.query_one("SELECT pg_backend_pid()", &[]).expect("pid").get(0);
        let (sql, statements) = channel::<String>();
        let (results, done) = channel();
        std::thread::spawn(move || {
            for sql in statements {
                if results.send(run(&mut c, &sql)).is_err() {
                    return;
                }
            }
        });
        Session { pid, sql, done, running: false }
    }
}

/// The outcome of `sql`: its rows and command counts, or its error.
fn run(c: &mut Client, sql: &str) -> String {
    match c.simple_query(sql) {
        Ok(messages) => {
            let mut out: Vec<String> = Vec::new();
            for m in messages {
                match m {
                    SimpleQueryMessage::Row(r) => {
                        let cols: Vec<&str> = (0..r.len()).map(|i| r.get(i).unwrap_or("null")).collect();
                        out.push(format!("({})", cols.join(", ")));
                    }
                    SimpleQueryMessage::CommandComplete(n) => out.push(n.to_string()),
                    _ => {}
                }
            }
            out.join(" ")
        }
        Err(e) => {
            let Some(d) = e.as_db_error() else { return format!("connection error: {e}") };
            // PostgreSQL reports an error before it frees the transaction's locks. It has done
            // so when it answers again.
            if let Err(e) = c.simple_query("") {
                return format!("connection error after {d}: {e}");
            }
            let mut out = format!("ERROR {} {}", d.code().code(), d.message());
            // A deadlock's detail names processes and transactions.
            if let Some(detail) = d.detail().filter(|_| d.code().code() != "40P01") {
                let _ = write!(out, " | {detail}");
            }
            out
        }
    }
}

/// Runs one schedule and returns its lines with the results it had.
fn replay(lines: &[&str]) -> String {
    let db = TestDb::new();
    let mut observer = db.connect();
    let mut sessions: BTreeMap<&str, Session> = BTreeMap::new();
    let mut out = String::new();
    for line in lines {
        let _ = writeln!(out, "{line}");
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        // `sleep MS`: time passes, for a limit that applies to each wait.
        if let Some(ms) = line.strip_prefix("sleep ") {
            std::thread::sleep(Duration::from_millis(ms.parse().expect("milliseconds")));
            continue;
        }
        let to_return = line.strip_suffix("...");
        if to_return.is_none() {
            let (name, sql) = line.split_once(": ").unwrap_or_else(|| panic!("not a step: {line}"));
            let s = sessions.entry(name).or_insert_with(|| Session::start(&db));
            assert!(!s.running, "{name} is still waiting at: {line}\n{out}");
            s.sql.send(sql.to_owned()).expect("send");
            s.running = true;
        }
        // The session of this step first: what it did may let the others go on.
        let stepped = to_return.or_else(|| line.split_once(": ").map(|(name, _)| name));
        let start = Instant::now();
        let mut running: Vec<_> = sessions.iter_mut().filter(|(_, s)| s.running).collect();
        running.sort_by_key(|(name, _)| stepped != Some(**name));
        let mut results = BTreeMap::new();
        for (name, s) in running {
            loop {
                if let Ok(result) = s.done.recv_timeout(Duration::from_millis(2)) {
                    s.running = false;
                    results.insert(*name, format!("> {name}: {result}\n"));
                    break;
                }
                let waits: i64 =
                    observer.query_one("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted", &[&s.pid]).expect("pg_locks").get(0);
                if waits > 0 && to_return != Some(*name) {
                    if stepped == Some(*name) {
                        results.insert(*name, format!("> {name} waits\n"));
                    }
                    break;
                }
                assert!(start.elapsed() < SETTLED, "{name} neither returned nor waited\n{out}");
            }
        }
        out.extend(results.into_values());
    }
    let waiting: Vec<_> = sessions.iter().filter(|(_, s)| s.running).map(|(n, _)| n).collect();
    assert!(waiting.is_empty(), "{waiting:?} still waiting at the end of\n{out}");
    out
}

/// Replays every schedule, a few at a time, and returns them in order.
fn replay_all(schedules: &[&str]) -> Vec<String> {
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut mine = Vec::new();
        while let i = next.fetch_add(1, Ordering::Relaxed)
            && let Some(schedule) = schedules.get(i)
        {
            let steps: Vec<&str> = schedule.lines().filter(|l| !l.starts_with('>')).collect();
            let got = std::panic::catch_unwind(|| replay(&steps)).unwrap_or_else(|e| {
                let why = e.downcast_ref::<String>().cloned().unwrap_or_else(|| "panicked".to_owned());
                format!("{}\nSTUCK {why}\n\n", steps[0])
            });
            mine.push((i, got));
        }
        mine
    };
    let mut results: Vec<(usize, String)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..8).map(|_| s.spawn(worker)).collect();
        workers.into_iter().flat_map(|w| w.join().expect("worker")).collect()
    });
    results.sort();
    results.into_iter().map(|(_, r)| r).collect()
}

#[test]
fn constraint_checks_wait_as_in_postgres() {
    let schedules: Vec<&str> = SCHEDULES.split_inclusive("\n\n").collect();
    let results = replay_all(&schedules);
    if std::env::var_os("PGMEM_RECORD").is_some() {
        assert!(std::env::var_os("PGMEM_TEST_DSN").is_some(), "results are recorded from PostgreSQL only");
        std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/constraint_waits.txt"), results.concat()).expect("write");
        return;
    }
    let wrong: Vec<String> = schedules
        .iter()
        .zip(&results)
        .filter(|(want, got)| *want != got)
        .map(|(want, got)| format!("--- expected\n{want}--- got\n{got}"))
        .collect();
    assert!(wrong.is_empty(), "{} of {} schedules differ\n{}", wrong.len(), schedules.len(), wrong.join("\n"));
}

/// What pgmem does between two waits; PostgreSQL has no such step to stop at. `hook(x)`, in an
/// index or a WHERE, stops session `b` each time it reads a stored row, without a lock wait,
/// until `go` has reached the count of `reads`.
struct Hooked {
    a: Client,
    pid: i32,
    b: std::thread::JoinHandle<Result<u64, (String, String)>>,
    /// Stopped last.
    _db: TestDb,
}

impl Hooked {
    /// Runs `sql` on `b`, after `setup` on both.
    fn start(tables: &str, setup: &str, sql: &'static str) -> Hooked {
        let db = TestDb::pgmem();
        let mut a = db.connect();
        a.batch_execute(
            "CREATE SEQUENCE reads MINVALUE 0; SELECT setval('reads', 0); CREATE SEQUENCE go MINVALUE 0; SELECT setval('go', 0);
             CREATE FUNCTION hook(x int) RETURNS boolean IMMUTABLE LANGUAGE plpgsql AS $$ BEGIN
               IF x = 0 AND current_setting('test.hook', true) = 'on' THEN
                 PERFORM nextval('reads');
                 WHILE (SELECT last_value FROM go) < (SELECT last_value FROM reads) LOOP PERFORM pg_sleep(0.001); END LOOP;
               END IF;
               RETURN true;
             END $$",
        )
        .expect("hook");
        a.batch_execute(tables).expect("tables");
        let mut c = db.connect();
        c.batch_execute("SET test.hook = 'on'").expect("on");
        c.batch_execute(setup).expect("setup");
        let pid = c.query_one("SELECT pg_backend_pid()", &[]).expect("pid").get(0);
        let b = std::thread::spawn(move || c.execute(sql, &[]).map_err(|e| (sqlstate(&e), message(&e))));
        Hooked { a, pid, b, _db: db }
    }

    /// Runs `change` on `a` each time `b` has read the row, up to its `last` read or until `b`
    /// returns. Returns the last read it answered.
    fn change(&mut self, last: i64, change: &str) -> i64 {
        let start = Instant::now();
        let answered: i64 = self.a.query_one("SELECT last_value FROM go", &[]).expect("go").get(0);
        for round in answered + 1..=last {
            loop {
                if self.b.is_finished() {
                    return round - 1;
                }
                assert!(start.elapsed() < SETTLED, "b still runs after {round} rounds");
                let reads: i64 = self.a.query_one("SELECT last_value FROM reads", &[]).expect("reads").get(0);
                if reads >= round {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            self.a.batch_execute(&format!("{change}; SELECT setval('go', {round})")).expect("change");
        }
        last
    }

    /// What `b` returned; it is not stopped any more.
    fn outcome(mut self) -> Result<u64, (String, String)> {
        self.a.batch_execute("SELECT setval('go', 1000000000)").expect("go");
        self.b.join().expect("b")
    }

    fn reads(&mut self) -> i64 {
        self.a.query_one("SELECT last_value FROM reads", &[]).expect("reads").get(0)
    }
}

const EXCLUDED: &str = "CREATE TABLE t (x int, r int4range, n int DEFAULT 0, EXCLUDE USING gist (r WITH &&) WHERE (hook(x)));
     INSERT INTO t VALUES (0, '[1,3)'); CREATE TABLE other (n int)";

/// #472 review: `ON CONFLICT DO NOTHING` under an exclusion constraint read the table again for
/// every commit, whichever table it was for, and so could go on for ever.
#[test]
fn commits_into_another_table_do_not_repeat_an_exclusion_check() {
    let insert = "INSERT INTO t VALUES (1, '[5,7)') ON CONFLICT DO NOTHING";
    let mut h = Hooked::start(EXCLUDED, "", insert);
    h.change(i64::MAX, "INSERT INTO other VALUES (1)");
    assert_eq!((h.reads(), h.outcome()), (1, Ok(1)), "one look at the table");
    // A row committed into the table itself while it is read is seen: it conflicts, or it doesn't.
    for (range, inserted) in [("[6,8)", 0), ("[8,9)", 1)] {
        let mut h = Hooked::start(EXCLUDED, "", insert);
        assert_eq!(h.change(1, &format!("INSERT INTO t VALUES (2, '{range}')")), 1);
        assert_eq!(h.outcome(), Ok(inserted), "{range}");
    }
}

/// The row a check or a statement meets is replaced each time before it gets to it, so it starts
/// over each time and never waits: a cancel request and `statement_timeout` end it.
#[test]
fn a_check_that_keeps_starting_over_can_be_cancelled_and_times_out() {
    let unique = "CREATE TABLE t (x int, n int DEFAULT 0, k int); CREATE UNIQUE INDEX ON t (k, hook(x)); INSERT INTO t VALUES (0, 0, 7)";
    let cases = [
        ("exclusion", EXCLUDED, "INSERT INTO t VALUES (1, '[2,4)') ON CONFLICT DO NOTHING"),
        ("unique", unique, "INSERT INTO t VALUES (1, 0, 7)"),
        ("on conflict", unique, "INSERT INTO t VALUES (1, 0, 7) ON CONFLICT DO NOTHING"),
        ("rerun", unique, "UPDATE t SET k = 8 WHERE hook(x)"),
    ];
    for (name, tables, sql) in cases {
        let mut h = Hooked::start(tables, "", sql);
        assert_eq!(h.change(5, "UPDATE t SET n = n + 1"), 5, "{name}");
        let cancel = format!("UPDATE t SET n = n + 1; SELECT pg_cancel_backend({})", h.pid);
        let rounds = h.change(20, &cancel);
        let cancelled = Err(("57014".to_owned(), "canceling statement due to user request".to_owned()));
        assert_eq!(h.outcome(), cancelled, "{name}, after {rounds} rounds");

        let mut h = Hooked::start(tables, "SET statement_timeout = '200ms'", sql);
        h.change(i64::MAX, "UPDATE t SET n = n + 1");
        let timed_out = Err(("57014".to_owned(), "canceling statement due to statement timeout".to_owned()));
        assert_eq!(h.outcome(), timed_out, "{name}");
    }
}

/// The extended protocol commits a statement outside a block at Sync: its checks, too, may wait
/// for longer than `statement_timeout`.
#[test]
fn a_commit_at_sync_waits_for_longer_than_statement_timeout() {
    let db = TestDb::new();
    let (mut a, mut d) = (db.connect(), db.connect());
    a.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE c (p int REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    )
    .expect("tables");
    let pid: i32 = d.query_one("SELECT pg_backend_pid()", &[]).expect("pid").get(0);
    d.batch_execute("SET statement_timeout = '500ms'").expect("timeout");
    let mut txn = a.transaction().expect("begin");
    txn.execute("DELETE FROM p", &[]).expect("delete");
    let d = std::thread::spawn(move || d.execute("INSERT INTO c VALUES (1)", &[]).map_err(|e| (sqlstate(&e), message(&e))));
    let start = Instant::now();
    let waits = "SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted";
    while txn.query_one(waits, &[&pid]).expect("pg_locks").get::<_, i64>(0) == 0 {
        assert!(!d.is_finished(), "d did not wait: {:?}", d.join());
        assert!(start.elapsed() < SETTLED, "d neither returned nor waited");
        std::thread::sleep(Duration::from_millis(1));
    }
    txn.query_one("SELECT pg_sleep(0.6)", &[]).expect("sleep");
    txn.rollback().expect("rollback");
    assert_eq!(d.join().expect("d"), Ok(1));
}
