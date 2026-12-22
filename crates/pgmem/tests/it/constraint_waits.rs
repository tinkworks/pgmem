//! Constraint checks against rows other transactions are writing (#458): schedules of several
//! sessions, compared step by step with PostgreSQL 18.
//!
//! `constraint_waits.txt` holds the schedules and what each step did. A line `a: SQL` runs SQL
//! on session `a`; the `>` lines after it are the results: what `a` returned, or `a waits` for
//! another transaction, and which waiting sessions the step let go on. `a...` waits for `a` to
//! return by itself (a timeout, a deadlock). The results are recorded from PostgreSQL, never
//! written by hand: `PGMEM_RECORD=1` with `PGMEM_TEST_DSN` set rewrites them.
//!
//! No step sleeps for a fixed time: a session has returned, or `pg_locks` shows it waiting.

use crate::support::TestDb;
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
