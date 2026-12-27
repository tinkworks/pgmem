//! `--fuzz`: no input may abort the process. Seeded inputs for three entry points:
//!
//! - `wire`: a connection's bytes, sent to a server: the protocol v3 message decoder, parameter
//!   values in both formats, COPY data;
//! - `parse`: SQL text through `pgmem_parse::parse`;
//! - `execute`: batches through `Embedded::session().execute_batch`.
//!
//! Each target first gets the files of `fuzz/` as they are (inputs that once broke pgmem), then
//! generated cases: those files and the corpus' statements, mutated ([`crate::mutate`]).
//!
//! A stack overflow or a failed allocation can't be caught, so the cases run in worker processes
//! that say which case they start. A case fails when it ends the worker, panics where nothing
//! catches it, or takes the worker past [`MEMORY_LIMIT_KB`]. What is only reported: a panic
//! `execute_batch` turned into an XX000 error, and a case stopped after [`TIME_LIMIT`] (a
//! mutated join or loop can rightly take forever).

use crate::generate::Rng;
use crate::{corpus, mutate};
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const DEFAULT_SEED: u64 = 1;
/// Cases of each target without `--cases`: what CI runs.
const DEFAULT_CASES: u64 = 4000;
/// Resident memory of a worker (read from /proc: on Linux only). PostgreSQL's strings end at 1 GB.
const MEMORY_LIMIT_KB: u64 = 1 << 20;
const TIME_LIMIT: Duration = Duration::from_secs(5);
/// Cases one worker runs before the next takes over, so that memory kept from case to case
/// isn't taken for one case's.
const CASES_PER_WORKER: u64 = 200;
/// How a worker ends itself when a case is past a limit.
const STOPPED: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Wire,
    Parse,
    Execute,
    /// Cases that fail in every way a case can, for this harness' own test.
    Broken,
}

impl Target {
    const ALL: [Target; 3] = [Target::Wire, Target::Parse, Target::Execute];

    pub fn from_name(name: &str) -> Option<Target> {
        [Target::Wire, Target::Parse, Target::Execute, Target::Broken].into_iter().find(|t| t.name() == name)
    }

    fn name(self) -> &'static str {
        match self {
            Target::Wire => "wire",
            Target::Parse => "parse",
            Target::Execute => "execute",
            Target::Broken => "broken",
        }
    }
}

pub struct Options {
    pub seed: Option<u64>,
    pub cases: Option<u64>,
    pub case: Option<u64>,
    /// Targets by name; none is all of them.
    pub targets: Vec<Target>,
}

/// The inputs cases are made from.
struct Seeds {
    /// The files of `fuzz/`, by name.
    files: Vec<(String, String)>,
    /// The corpus' statements, by file.
    corpus: Vec<Vec<String>>,
}

impl Seeds {
    fn read(root: &Path) -> Result<Seeds, String> {
        let dir = root.join("../fuzz");
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().is_some_and(|e| e == "sql") {
                let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                files.push((path.file_name().unwrap_or_default().to_string_lossy().into_owned(), text));
            }
        }
        files.sort();
        if files.is_empty() {
            return Err(format!("{}: no .sql files", dir.display()));
        }
        let corpus = corpus::discover(root)?;
        let corpus = corpus.iter().map(|f| f.records().map(|r| r.sql.clone()).collect::<Vec<_>>());
        Ok(Seeds { files, corpus: corpus.filter(|f| !f.is_empty()).collect() })
    }

    fn statement(&self, rng: &mut Rng) -> &str {
        if rng.chance(3) {
            return &self.files[rng.below(self.files.len())].1;
        }
        let file = &self.corpus[rng.below(self.corpus.len())];
        &file[rng.below(file.len())]
    }
}

/// What a case gives its target.
#[derive(Debug, PartialEq, Eq)]
enum Input {
    Bytes(Vec<u8>),
    /// Batches of one session.
    Sql(Vec<String>),
}

impl Input {
    fn bytes(&self) -> Vec<u8> {
        match self {
            Input::Bytes(b) => b.clone(),
            Input::Sql(batches) => batches.join("\n-- next batch\n").into_bytes(),
        }
    }
}

/// Whether a worker may run `sql`. COPY can write to any file the mutated text names, and
/// `pg_sleep` only waits. (COPY's own code is run by `wire`, on fixed statements.)
fn may_run(sql: &str) -> bool {
    let sql = sql.to_ascii_lowercase();
    !sql.contains("copy") && !sql.contains("pg_sleep")
}

/// Case `case` of `target`: a file of `fuzz/` first, then the generated ones.
fn input(target: Target, seeds: &Seeds, seed: u64, case: u64) -> Input {
    if target == Target::Broken {
        return Input::Sql(vec![case.to_string()]);
    }
    if let Some((_, text)) = usize::try_from(case).ok().and_then(|i| seeds.files.get(i)) {
        return if target == Target::Wire { Input::Bytes(mutate::both_protocols(text)) } else { Input::Sql(vec![text.clone()]) };
    }
    let mut rng = Rng::for_case(seed, case);
    let rng = &mut rng;
    match target {
        Target::Wire => {
            let sql = seeds.statement(rng);
            Input::Bytes(mutate::stream(rng, if may_run(sql) { sql } else { "select 1" }))
        }
        Target::Parse => {
            let (sql, other) = (seeds.statement(rng), seeds.statement(rng));
            Input::Sql(vec![mutate::sql(rng, sql, other, true)])
        }
        Target::Execute => {
            // The start of a corpus file makes the tables the statements after it use.
            let file = &seeds.corpus[rng.below(seeds.corpus.len())];
            let from = if rng.chance(70) { 0 } else { rng.below(file.len()) };
            let mut batches: Vec<String> = file[from..].iter().take(1 + rng.below(10)).cloned().collect();
            if rng.chance(10) {
                batches.push(seeds.statement(rng).to_owned());
            }
            for i in 0..batches.len() {
                if i + 1 == batches.len() || rng.chance(25) {
                    let other = seeds.statement(rng);
                    batches[i] = mutate::sql(rng, &batches[i], other, false);
                }
            }
            batches.retain(|b| may_run(b));
            Input::Sql(batches)
        }
        Target::Broken => Input::Sql(Vec::new()),
    }
}

/// The panics of this process since the last look, with their place.
static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn take_panics() -> Vec<String> {
    std::mem::take(&mut *PANICS.lock().unwrap_or_else(PoisonError::into_inner))
}

fn one_line(s: &str) -> String {
    s.chars().take(300).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// A line for the parent. It must be out before the case can end the process.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// A field of /proc/self/status, in kB.
fn memory_kb(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|l| l.strip_prefix(field))?.split_whitespace().next()?.parse().ok()
}

/// Ends the process when the case that runs passes a limit.
fn watch(started: &'static Mutex<Option<Instant>>) {
    loop {
        std::thread::sleep(Duration::from_millis(20));
        if memory_kb("VmRSS:").is_some_and(|kb| kb > MEMORY_LIMIT_KB) {
            say("memory");
            std::process::exit(STOPPED);
        }
        let started = *started.lock().unwrap_or_else(PoisonError::into_inner);
        if started.is_some_and(|t| t.elapsed() > TIME_LIMIT) {
            say("time");
            std::process::exit(STOPPED);
        }
    }
}

/// One connection that sends `bytes` and reads until the server closes it.
fn send(addr: SocketAddr, bytes: &[u8]) -> std::io::Result<()> {
    let mut c = TcpStream::connect(addr)?;
    let mut answers = c.try_clone()?;
    std::thread::scope(|s| {
        // The server may answer before it has read everything, and close on a broken message.
        s.spawn(move || {
            let _ = c.write_all(bytes);
            let _ = c.shutdown(Shutdown::Write);
        });
        let _ = std::io::copy(&mut answers, &mut std::io::sink());
    });
    Ok(())
}

/// Runs a case; an error is a failure the process survived.
fn run_case(target: Target, server: Option<&pgmem::Server>, input: Input) -> Result<(), String> {
    match (target, input) {
        (Target::Wire, Input::Bytes(bytes)) => {
            let server = server.ok_or("no server")?;
            send(server.addr(), &bytes).map_err(|e| format!("the server doesn't answer: {e}"))
        }
        (Target::Parse, Input::Sql(batches)) => {
            for sql in batches {
                drop(pgmem_parse::parse(&sql));
            }
            Ok(())
        }
        (Target::Execute, Input::Sql(batches)) => {
            let mut session = pgmem::Embedded::new().session();
            for sql in batches {
                drop(session.execute_batch(&sql));
            }
            Ok(())
        }
        (Target::Broken, Input::Sql(batches)) => {
            broken(batches.first().map_or("", String::as_str));
            Ok(())
        }
        _ => Err("an input for another target".into()),
    }
}

fn broken(case: &str) {
    fn recurse(n: u64) -> u64 {
        let frame = std::hint::black_box([n; 128]);
        if n == u64::MAX { 0 } else { recurse(n + 1) + frame[0] }
    }
    match case {
        "0" => panic!("on purpose"),
        "1" => drop(std::hint::black_box(recurse(0))),
        "2" => {
            // Touched, or the pages never count.
            let mut kept = Vec::new();
            loop {
                kept.push(std::hint::black_box(vec![1u8; 16 << 20]));
            }
        }
        _ => {}
    }
}

/// `--fuzz-worker`: runs the cases of a range, and says how each went.
pub fn worker(root: &Path, target: Target, seed: u64, cases: std::ops::Range<u64>) -> Result<(), String> {
    static STARTED: Mutex<Option<Instant>> = Mutex::new(None);
    let seeds = Seeds::read(root)?;
    std::panic::set_hook(Box::new(|info| {
        let what = info.payload().downcast_ref::<&str>().copied().or_else(|| info.payload().downcast_ref::<String>().map(String::as_str));
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        PANICS.lock().unwrap_or_else(PoisonError::into_inner).push(one_line(&format!("{at}: {}", what.unwrap_or("?"))));
    }));
    let server = if target == Target::Wire { Some(pgmem::Server::start().map_err(|e| e.to_string())?) } else { None };
    std::thread::spawn(|| watch(&STARTED));
    // `parse` needs the stack the server gives it.
    let cases = move || {
        pgmem_types::stack::set_budget(pgmem_types::stack::SERVER_BUDGET);
        for case in cases {
            let input = input(target, &seeds, seed, case);
            say(&format!("case {case}"));
            // Resets the peak (VmHWM) to what is in use now.
            let _ = std::fs::write("/proc/self/clear_refs", "5");
            *STARTED.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
            let run = std::panic::AssertUnwindSafe(|| run_case(target, server.as_ref(), input));
            let outcome = std::panic::catch_unwind(run).unwrap_or_else(|_| Err(String::new()));
            *STARTED.lock().unwrap_or_else(PoisonError::into_inner) = None;
            let panics = take_panics();
            if memory_kb("VmHWM:").is_some_and(|kb| kb > MEMORY_LIMIT_KB) {
                say("memory");
                std::process::exit(STOPPED);
            }
            match (outcome, panics.first()) {
                // `execute_batch` made it an error, and the session goes on.
                (Ok(()), Some(panic)) if target == Target::Execute => say(&format!("caught {panic}")),
                (_, Some(panic)) => say(&format!("failed panicked at {panic}")),
                (Err(e), None) => say(&format!("failed {}", one_line(&e))),
                (Ok(()), None) => {}
            }
        }
        say("done");
    };
    let stack = pgmem_types::stack::SERVER_THREAD_STACK;
    let thread = std::thread::Builder::new().name("cases".into()).stack_size(stack).spawn(cases).map_err(|e| e.to_string())?;
    thread.join().map_err(|_| "the cases' thread panicked".to_owned())
}

/// What a run found, by target and case.
#[derive(Default)]
struct Found {
    failed: BTreeMap<(Target, u64), String>,
    caught: BTreeMap<(Target, u64), String>,
    timed_out: BTreeMap<(Target, u64), String>,
}

/// Runs `cases` in workers, a new one after each case that ends one.
fn run_range(root: &Path, target: Target, seed: u64, mut cases: std::ops::Range<u64>, found: &Mutex<Found>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    while !cases.is_empty() {
        let mut child = Command::new(&exe)
            .arg("--root")
            .arg(root)
            .args(["--fuzz-worker", target.name(), &seed.to_string(), &cases.start.to_string(), &cases.end.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start a worker: {e}"))?;
        let (mut current, mut stopped, mut done) = (None, None, false);
        let stderr = child.stderr.take();
        let last_words = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.map(|mut s| s.read_to_end(&mut bytes));
            String::from_utf8_lossy(&bytes).into_owned()
        });
        for line in child.stdout.take().into_iter().flat_map(|s| BufReader::new(s).lines()).map_while(Result::ok) {
            let (word, rest) = line.split_once(' ').unwrap_or((&line, ""));
            let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
            match (word, current) {
                ("case", _) => current = rest.parse::<u64>().ok(),
                ("done", _) => done = true,
                ("memory" | "time", _) => stopped = Some(word == "memory"),
                ("failed", Some(c)) => drop(found.failed.insert((target, c), rest.to_owned())),
                ("caught", Some(c)) => drop(found.caught.insert((target, c), rest.to_owned())),
                _ => {}
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let last_words = last_words.join().unwrap_or_default();
        if done {
            return Ok(());
        }
        let Some(case) = current else { return Err(format!("a worker ended before its first case ({status}): {last_words}")) };
        let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
        match stopped {
            Some(true) => found.failed.insert((target, case), format!("took more than {} MB", MEMORY_LIMIT_KB >> 10)),
            Some(false) => found.timed_out.insert((target, case), format!("stopped after {} s", TIME_LIMIT.as_secs())),
            None => found.failed.insert((target, case), format!("ended the process ({status}): {}", one_line(last_words.trim()))),
        };
        cases.start = case + 1;
    }
    Ok(())
}

/// Runs the cases; true when none failed. Failing inputs are written to `target/fuzz/`.
pub fn run(root: &Path, options: &Options) -> Result<bool, String> {
    let seeds = Seeds::read(root)?;
    let seed = options.seed.unwrap_or(DEFAULT_SEED);
    let files = seeds.files.len() as u64;
    let cases = options.case.map_or(0..files + options.cases.unwrap_or(DEFAULT_CASES), |c| c..c + 1);
    let targets = if options.targets.is_empty() { Target::ALL.to_vec() } else { options.targets.clone() };
    let mut ranges = Vec::new();
    for target in &targets {
        for start in cases.clone().step_by(usize::try_from(CASES_PER_WORKER).unwrap_or(1)) {
            ranges.push((*target, start..(start + CASES_PER_WORKER).min(cases.end)));
        }
    }
    let found = Mutex::new(Found::default());
    let next = AtomicU64::new(0);
    let began = Instant::now();
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|s| {
        let lanes: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| -> Result<(), String> {
                    while let Some((target, range)) = usize::try_from(next.fetch_add(1, Ordering::Relaxed)).ok().and_then(|i| ranges.get(i))
                    {
                        run_range(root, *target, seed, range.clone(), &found)?;
                    }
                    Ok(())
                })
            })
            .collect();
        lanes.into_iter().try_for_each(|l| l.join().unwrap_or_else(|_| Err("a lane panicked".into())))
    })?;
    let found = found.into_inner().unwrap_or_else(PoisonError::into_inner);
    let dir: PathBuf = root.join("../target/fuzz");
    for (kind, cases) in [("caught", &found.caught), ("timed out", &found.timed_out), ("FAILED", &found.failed)] {
        for ((target, case), what) in cases {
            println!("{kind} {} --seed {seed} --case {case}: {what}", target.name());
            let bytes = input(*target, &seeds, seed, *case).bytes();
            let path = dir.join(format!("{}-{seed}-{case}", target.name()));
            std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes)).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    println!(
        "fuzz: seed {seed}, {} cases of each of {} target(s) in {} s: {} failed, {} panics caught, {} timed out",
        cases.end - cases.start,
        targets.len(),
        began.elapsed().as_secs(),
        found.failed.len(),
        found.caught.len(),
        found.timed_out.len()
    );
    if !found.failed.is_empty() {
        println!("inputs are in target/fuzz/; run one again with: cargo run -p pgmem-conformance -- --fuzz TARGET --seed N --case N");
    }
    Ok(found.failed.is_empty())
}
