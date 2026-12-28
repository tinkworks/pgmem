//! Time and peak memory of start-up, open sessions (#426), key lookups (#421), catalog inspection (#427) and bulk
//! inserts (#218), on fixed inputs:
//!
//! ```text
//! cargo bench -p pgmem                 # everything
//! cargo bench -p pgmem -- select       # the cases whose name contains "select"
//! cargo bench -p pgmem -- --short      # small inputs, few runs: CI's check that the suite works
//! ```
//!
//! Each case runs in a process of its own, so its peak memory is no other case's. The peak is the
//! whole process's resident memory, the case's set-up included, as Linux reports it (`VmHWM`);
//! other systems print `n/a`. The time leaves the set-up and the dropping of databases out.

#[path = "../tests/it/inspect_schema.rs"]
mod inspect_schema;

use pgmem::{Embedded, EmbeddedSession, Server};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

/// Set in a case's own process, to the case's name.
const CASE: &str = "PGMEM_BENCH_CASE";

struct Case {
    name: String,
    /// What one run is.
    what: String,
    runs: u32,
    work: Work,
}

#[derive(Clone, Copy)]
enum Work {
    ServerStart,
    ServerFirstQuery,
    EmbeddedNew,
    EmbeddedFirstQuery,
    Sessions,
    Select { rows: u32 },
    Inspect { tables: u32 },
    Insert { rows: u32 },
}

fn cases(short: bool) -> Vec<Case> {
    let case = |name: &str, what: &str, runs: u32, work| Case { name: name.into(), what: what.into(), runs, work };
    let starts = if short { 5 } else { 200 };
    let mut out = vec![
        case("server_start", "`Server::start`", starts, Work::ServerStart),
        case("server_first_query", "`Server::start`, connect, `SELECT 1`", starts, Work::ServerFirstQuery),
        case("embedded_new", "`Embedded::new`", starts, Work::EmbeddedNew),
        case("embedded_first_query", "`Embedded::new`, `session`, `SELECT 1`", starts, Work::EmbeddedFirstQuery),
        case(
            &format!("sessions_{}", starts * 10),
            &format!("`session`, `SELECT 1`, {} sessions left open", starts * 10),
            starts * 10,
            Work::Sessions,
        ),
    ];
    for rows in if short { [100, 1_000] } else { [1_000, 16_000] } {
        let what = format!("one `SELECT` by primary key, {rows} rows");
        out.push(case(&format!("select_by_key_{rows}"), &what, if short { 20 } else { 2_000 }, Work::Select { rows }));
    }
    for tables in if short { [5, 20] } else { [100, 1_000] } {
        let what = format!("pgmig's inspect, {tables} tables");
        out.push(case(&format!("inspect_{tables}"), &what, if short { 1 } else { 5 }, Work::Inspect { tables }));
    }
    let rows = if short { 500 } else { 10_000 };
    let what = format!("{rows} single-row `INSERT`s in one transaction");
    out.push(case(&format!("insert_{rows}"), &what, if short { 1 } else { 5 }, Work::Insert { rows }));
    out
}

/// The time of each run. What `run` returns is dropped outside the time.
fn time<T>(runs: u32, mut run: impl FnMut(u32) -> T) -> Vec<Duration> {
    (0..runs)
        .map(|i| {
            let start = Instant::now();
            let out = run(i);
            let took = start.elapsed();
            drop(out);
            took
        })
        .collect()
}

fn exec(s: &mut EmbeddedSession, sql: &str) {
    for r in s.execute_batch(sql) {
        r.expect("statement");
    }
}

fn measure(work: Work, runs: u32) -> Vec<Duration> {
    match work {
        Work::ServerStart => time(runs, |_| Server::start().expect("start")),
        Work::ServerFirstQuery => time(runs, |_| {
            let server = Server::start().expect("start");
            let mut client = postgres::Client::connect(&server.conninfo(), postgres::NoTls).expect("connect");
            assert_eq!(client.query_one("SELECT 1", &[]).expect("query").get::<_, i32>(0), 1);
            (client, server)
        }),
        Work::EmbeddedNew => time(runs, |_| Embedded::new()),
        Work::EmbeddedFirstQuery => time(runs, |_| {
            let db = Embedded::new();
            let mut s = db.session();
            assert_eq!(s.query("SELECT 1").expect("query").rows, [[Some("1".to_owned())]]);
            (s, db)
        }),
        Work::Sessions => {
            let db = Embedded::new();
            let mut open = Vec::new();
            time(runs, |_| {
                let mut s = db.session();
                assert_eq!(s.query("SELECT 1").expect("query").rows, [[Some("1".to_owned())]]);
                open.push(s);
            })
        }
        Work::Select { rows } => {
            let db = Embedded::new();
            let mut s = db.session();
            exec(&mut s, "CREATE TABLE t (id serial PRIMARY KEY, k int, v text)");
            exec(&mut s, &format!("INSERT INTO t (k, v) SELECT i, 'x' FROM generate_series(1, {rows}) i"));
            time(runs, |i| {
                let id = 1 + (i * 7919) % rows;
                assert_eq!(s.query(&format!("SELECT v FROM t WHERE id = {id}")).expect("select").rows.len(), 1);
            })
        }
        Work::Inspect { tables } => {
            let db = Embedded::new();
            let mut s = db.session();
            exec(&mut s, &inspect_schema::tables(tables));
            exec(&mut s, "SET search_path = pg_catalog");
            let queries = inspect_schema::queries();
            time(runs, |_| {
                let rows: usize = queries.iter().map(|q| s.query(q).expect(q).rows.len()).sum();
                assert!(rows > tables as usize, "{rows} rows");
                for i in 1..=tables {
                    assert_eq!(s.query(&inspect_schema::sequence_lookup(i)).expect("lookup").rows.len(), 1);
                }
            })
        }
        Work::Insert { rows } => {
            // A database per run, made outside the time.
            let mut fresh: Vec<EmbeddedSession> = (0..runs).map(|_| Embedded::new().session()).collect();
            for s in &mut fresh {
                exec(s, "CREATE TABLE t (id int PRIMARY KEY, v text)");
            }
            time(runs, |_| {
                let mut s = fresh.pop().expect("a session per run");
                exec(&mut s, "BEGIN");
                for id in 1..=rows {
                    s.query(&format!("INSERT INTO t VALUES ({id}, 'x')")).expect("insert");
                }
                exec(&mut s, "COMMIT");
                assert_eq!(s.query("SELECT count(*) FROM t").expect("count").rows, [[Some(rows.to_string())]]);
                s
            })
        }
    }
}

/// This process's peak resident memory in KiB.
fn peak_kib() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).expect("VmHWM");
    Some(line.trim().trim_end_matches(" kB").parse().expect("VmHWM in kB"))
}

fn show(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1e3;
    match ms {
        ..1.0 => format!("{:.1} µs", ms * 1e3),
        ..100.0 => format!("{ms:.2} ms"),
        _ => format!("{ms:.0} ms"),
    }
}

/// Runs a case in this process and prints its cells of the table.
fn run_case(case: &Case) {
    let mut times = measure(case.work, case.runs);
    let first = times[0];
    times.sort();
    let median = times[times.len() / 2];
    let peak = peak_kib().map_or_else(|| "n/a".to_owned(), |k| format!("{:.1} MiB", k as f64 / 1024.0));
    println!("{} | {} | {} | {peak}", case.runs, show(first), show(median));
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let short = args.iter().any(|a| a == "--short");
    let cases = cases(short);
    if let Ok(name) = std::env::var(CASE) {
        run_case(cases.iter().find(|c| c.name == name).expect("a case of this name"));
        return ExitCode::SUCCESS;
    }
    // `cargo bench` adds `--bench`.
    if let Some(unknown) = args.iter().find(|a| a.starts_with('-') && !["--short", "--bench"].contains(&a.as_str())) {
        eprintln!("unknown option {unknown}");
        return ExitCode::FAILURE;
    }
    let filters: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let chosen: Vec<&Case> = cases.iter().filter(|c| filters.is_empty() || filters.iter().any(|f| c.name.contains(*f))).collect();
    if chosen.is_empty() {
        eprintln!("no case matches {filters:?}");
        return ExitCode::FAILURE;
    }
    println!("| Case | One run | Runs | First | Median | Peak memory |");
    println!("| --- | --- | --: | --: | --: | --: |");
    let exe = std::env::current_exe().expect("this program's path");
    for case in chosen {
        let out = Command::new(&exe).args(&args).env(CASE, &case.name).stderr(Stdio::inherit()).output().expect("run the case");
        if !out.status.success() {
            eprintln!("{} failed: {}", case.name, out.status);
            return ExitCode::FAILURE;
        }
        println!("| `{}` | {} | {} |", case.name, case.what, String::from_utf8_lossy(&out.stdout).trim());
    }
    ExitCode::SUCCESS
}
