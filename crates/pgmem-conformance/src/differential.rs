//! Runs generated statements (`generate.rs`) on pgmem and on PostgreSQL and compares the
//! answers: rows, column names and types, row counts, SQLSTATE and message.
//!
//! A case is a fresh schema, its tables, and statements that build on each other; it ends at
//! its first difference, because the two databases may differ from then on. A difference is
//! reduced to the statements it needs and printed as corpus records, with PostgreSQL's answer.
//!
//! `conformance/known_differences.txt` lists the bugs already known, each with its issue and
//! patterns for the statement and the two answers. A difference no entry matches fails the run;
//! with the default seed so does an entry that matches nothing: the bug is fixed, delete it.

use crate::corpus::{Expect, Record};
use crate::generate::{Generator, Relation, Rng, SCHEMA_SQL, Statement, schema};
use crate::runner::{Database, Target, error_of, render_value};
use postgres::{Client, NoTls, SimpleQueryMessage};
use regex::Regex;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const DEFAULT_SEED: u64 = 0x5EED_0439;
const DEFAULT_CASES: u64 = 1500;
const STATEMENTS: usize = 14;
const KNOWN: &str = "known_differences.txt";

/// One server's answer to a statement.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    expect: Expect,
    /// The row count of the command tag.
    count: Option<u64>,
}

impl Answer {
    fn failed(&self) -> bool {
        matches!(self.expect, Expect::Error { .. })
    }

    /// The error, or that there is none: what reducing a difference must not change.
    fn kind(&self) -> String {
        if self.failed() { self.describe() } else { "ok".to_owned() }
    }

    fn matches(&self, other: &Answer) -> bool {
        self.count == other.count && self.expect.matches(&other.expect)
    }

    fn describe(&self) -> String {
        match (&self.expect, self.count) {
            (Expect::Error { code, message }, _) => format!("error {code} {}", message.as_deref().unwrap_or("")),
            (Expect::Ok, count) => format!("ok, {} rows", count.unwrap_or(0)),
            (Expect::Rows { columns, rows, .. }, count) => {
                format!("{} rows\n    {columns}\n    {}", count.unwrap_or(0), rows.join("\n    "))
            }
        }
    }
}

/// What the patterns of the list are matched with: each answer without the columns and the rows
/// the other has too, so that an entry can't match on something both agree on.
fn contrast(want: &Answer, got: &Answer) -> (String, String) {
    let (Expect::Rows { columns: want_columns, rows: want_rows, .. }, Expect::Rows { columns: got_columns, rows: got_rows, .. }) =
        (&want.expect, &got.expect)
    else {
        return (want.describe(), got.describe());
    };
    // Columns differ by position; another number of them differs as a whole.
    let columns = |text: &str, other: &str| {
        let (these, others): (Vec<&str>, Vec<&str>) = (text.split(" | ").collect(), other.split(" | ").collect());
        let all = these.len() != others.len();
        let kept: Vec<&str> = these.iter().zip(&others).filter(|(a, b)| all || a != b).map(|(a, _)| *a).collect();
        if all { text.to_owned() } else { kept.join(" | ") }
    };
    let only = |answer: &Answer, columns: String, rows: &[String], other: &[String]| {
        let mut others: Vec<&String> = other.iter().collect();
        let mut kept = vec![format!("{} rows", answer.count.unwrap_or(0))];
        kept.extend(Some(columns).filter(|c| !c.is_empty()));
        for row in rows {
            match others.iter().position(|o| *o == row) {
                Some(i) => _ = others.swap_remove(i),
                None => kept.push(row.clone()),
            }
        }
        if kept.len() == 1 { format!("{}, in another order", kept[0]) } else { kept.join("\n    ") }
    };
    (
        only(want, columns(want_columns, got_columns), want_rows, got_rows),
        only(got, columns(got_columns, want_columns), got_rows, want_rows),
    )
}

fn ask(client: &mut Client, statement: &Statement) -> Answer {
    // Describe gives the result types a driver sees; the simple query gives the text values.
    let columns = match client.prepare(&statement.sql) {
        Ok(s) => s.columns().iter().map(|c| format!("{}:{}", c.name(), c.type_().name())).collect::<Vec<_>>(),
        Err(e) => return Answer { expect: error_of(&e), count: None },
    };
    match client.simple_query(&statement.sql) {
        Err(e) => Answer { expect: error_of(&e), count: None },
        Ok(messages) => {
            let mut rows = Vec::new();
            let mut count = None;
            for m in &messages {
                match m {
                    SimpleQueryMessage::Row(row) => {
                        rows.push((0..row.len()).map(|i| render_value(row.get(i))).collect::<Vec<_>>().join(" | "));
                    }
                    SimpleQueryMessage::CommandComplete(n) => count = Some(*n),
                    _ => {}
                }
            }
            let expect =
                if columns.is_empty() { Expect::Ok } else { Expect::Rows { sort: !statement.ordered, columns: columns.join(" | "), rows } };
            Answer { expect, count }
        }
    }
}

/// A connection to one server, in a schema that each case empties.
struct Session {
    client: Client,
    db: Database,
    in_transaction: bool,
}

impl Session {
    fn open(target: &Target) -> Result<Session, String> {
        let db = Database::create(target)?;
        let client = Self::connect(&db)?;
        Ok(Session { client, db, in_transaction: false })
    }

    fn connect(db: &Database) -> Result<Client, String> {
        let mut client = Client::connect(&db.conninfo, NoTls).map_err(|e| format!("connect: {e}"))?;
        client
            .batch_execute(
                "SET timezone = 'UTC'; SET client_min_messages = error; SET statement_timeout = '20s'; SET search_path = cases, pg_catalog",
            )
            .map_err(|e| format!("session settings: {e}"))?;
        Ok(client)
    }

    /// Empties the schema and, for a case inside one transaction, opens it.
    fn start(&mut self, transaction: bool) -> Result<(), String> {
        if self.client.is_closed() {
            self.client = Self::connect(&self.db)?;
        }
        let begin = if transaction { "BEGIN" } else { "" };
        self.in_transaction = transaction;
        self.client
            .batch_execute(&format!("ROLLBACK; DROP SCHEMA IF EXISTS cases CASCADE; CREATE SCHEMA cases; {begin}"))
            .map_err(|e| format!("start a case: {e}"))
    }

    /// Runs one statement; in a transaction a failure undoes only that statement.
    fn run(&mut self, statement: &Statement) -> Answer {
        if !self.in_transaction {
            return ask(&mut self.client, statement);
        }
        if let Err(e) = self.client.batch_execute("SAVEPOINT s") {
            return Answer { expect: error_of(&e), count: None };
        }
        let answer = ask(&mut self.client, statement);
        let end = if answer.failed() { "ROLLBACK TO s; RELEASE s" } else { "RELEASE s" };
        match self.client.batch_execute(end) {
            Err(e) if !answer.failed() => Answer { expect: error_of(&e), count: None },
            _ => answer,
        }
    }

    fn relations(&mut self) -> Result<Vec<Relation>, String> {
        let messages = self.client.simple_query(SCHEMA_SQL).map_err(|e| format!("read the schema: {e}"))?;
        let rows: Vec<Vec<String>> = messages
            .iter()
            .filter_map(|m| match m {
                SimpleQueryMessage::Row(r) => Some((0..r.len()).map(|i| r.get(i).unwrap_or("").to_owned()).collect()),
                _ => None,
            })
            .collect();
        Ok(schema(&rows))
    }
}

struct Difference {
    case: u64,
    /// The statements needed to reproduce it, the one that differs last.
    script: Vec<(Statement, Answer)>,
    pgmem: Answer,
    transaction: bool,
    /// The entry of the list that covers it.
    known: Option<usize>,
}

impl Difference {
    fn sql(&self) -> &str {
        self.script.last().map_or("", |(s, _)| &s.sql)
    }

    /// The seed, the statement and both answers, then corpus records with PostgreSQL's.
    fn render(&self, seed: u64) -> String {
        let want = self.script.last().map(|(_, a)| a.describe()).unwrap_or_default();
        let mut out = format!(
            "DIFFERENCE --seed {seed} --case {}\n  {}\n  PostgreSQL: {want}\n  pgmem:      {}\n\n",
            self.case,
            self.sql(),
            self.pgmem.describe()
        );
        let control = |sql: &str| (Statement { sql: sql.to_owned(), ordered: false }, Answer { expect: Expect::Ok, count: None });
        let mut script = self.script.clone();
        if self.transaction {
            script.insert(0, control("BEGIN"));
            script.push(control("ROLLBACK"));
        }
        for (statement, answer) in script {
            let record = Record { line: 0, connection: None, sql: statement.sql, expect: answer.expect, key: String::new() };
            out.push_str(&record.render());
            out.push('\n');
        }
        out
    }
}

/// pgmem and the reference it must match.
struct Pair<'k> {
    known: &'k [Known],
    /// Reduce known differences too, not only new ones.
    reduce_known: bool,
    reference: Session,
    pgmem: Session,
}

impl Pair<'_> {
    fn start(&mut self, transaction: bool) -> Result<(), String> {
        self.reference.start(transaction)?;
        self.pgmem.start(transaction)
    }

    /// Runs `script` on fresh schemas; both answers to its last statement, if they differ.
    fn replay(&mut self, script: &[Statement], transaction: bool) -> Result<Option<(Vec<Answer>, Answer)>, String> {
        self.start(transaction)?;
        let mut answers = Vec::new();
        let mut last = None;
        for s in script {
            answers.push(self.reference.run(s));
            last = Some(self.pgmem.run(s));
        }
        Ok(match (answers.last(), last) {
            (Some(want), Some(got)) if !want.matches(&got) => Some((answers, got)),
            _ => None,
        })
    }

    /// Leaves out every earlier statement (and the transaction) the difference doesn't need.
    fn reduce(&mut self, case: u64, mut script: Vec<Statement>, mut transaction: bool) -> Result<Option<Difference>, String> {
        let Some(mut found) = self.replay(&script, transaction)? else { return Ok(None) };
        let mut i = script.len() - 1;
        let kind = |f: &(Vec<Answer>, Answer)| (f.0.last().map(Answer::kind), f.1.kind());
        let wanted = kind(&found);
        if transaction && let Some(f) = self.replay(&script, false)?.filter(|f| kind(f) == wanted) {
            (found, transaction) = (f, false);
        }
        while i > 0 {
            i -= 1;
            let mut shorter = script.clone();
            shorter.remove(i);
            if let Some(f) = self.replay(&shorter, transaction)?.filter(|f| kind(f) == wanted) {
                (found, script) = (f, shorter);
            }
        }
        let (answers, pgmem) = found;
        Ok(Some(Difference { case, script: script.into_iter().zip(answers).collect(), pgmem, transaction, known: None }))
    }

    /// Generates and runs one case, up to its first difference. `ran` hears of each statement
    /// whether it succeeded.
    fn case(&mut self, seed: u64, case: u64, ran: &mut dyn FnMut(bool)) -> Result<Option<Difference>, String> {
        let mut generator = Generator::new(Rng::for_case(seed, case));
        let transaction = generator.begin();
        self.start(transaction)?;
        let mut done: Vec<Statement> = Vec::new();
        let mut queue = generator.setup();
        queue.reverse();
        let mut generated = 0;
        loop {
            let statement = match queue.pop() {
                Some(s) => s,
                None if generated == STATEMENTS => return Ok(None),
                None => {
                    generated += 1;
                    generator.statement(&self.reference.relations()?)
                }
            };
            let want = self.reference.run(&statement);
            let got = self.pgmem.run(&statement);
            ran(!want.failed());
            done.push(statement);
            if !want.matches(&got) {
                let (postgres, pgmem) = contrast(&want, &got);
                // A probe of the table shows what the statement before it did.
                let from = if done.last().is_some_and(|s| s.sql.starts_with("SELECT * FROM ")) { 2 } else { 1 };
                let sql: Vec<&str> = done[done.len().saturating_sub(from)..].iter().map(|s| s.sql.as_str()).collect();
                let known = self.known.iter().position(|k| k.covers(&sql.join(";\n"), &postgres, &pgmem));
                if (known.is_none() || self.reduce_known)
                    && let Some(d) = self.reduce(case, done.clone(), transaction)?
                {
                    return Ok(Some(Difference { known, ..d }));
                }
                // Known, or not repeatable from the start: as it happened.
                let mut script: Vec<_> = done.into_iter().map(|s| (s, Answer { expect: Expect::Ok, count: None })).collect();
                if let Some(last) = script.last_mut() {
                    last.1 = want;
                }
                return Ok(Some(Difference { case, script, pgmem: got, transaction, known }));
            }
            if want.failed() {
                // It changed nothing, so the difference to come doesn't need it.
                done.pop();
            }
        }
    }
}

#[derive(Default)]
struct Totals {
    statements: u64,
    succeeded: u64,
}

/// Runs the cases on a few connections at once; differences in case order.
fn compare(
    reference: &Target,
    seed: u64,
    cases: std::ops::Range<u64>,
    known: &[Known],
    reduce_known: bool,
) -> Result<(Vec<Difference>, Totals), String> {
    let next = AtomicU64::new(cases.start);
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
    let results: Vec<Result<(Vec<Difference>, Totals), String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut pair =
                        Pair { known, reduce_known, reference: Session::open(reference)?, pgmem: Session::open(&Target::Pgmem)? };
                    let (mut found, mut totals) = (Vec::new(), Totals::default());
                    loop {
                        let case = next.fetch_add(1, Ordering::Relaxed);
                        if case >= cases.end {
                            return Ok((found, totals));
                        }
                        let mut ran = |ok: bool| {
                            totals.statements += 1;
                            totals.succeeded += u64::from(ok);
                        };
                        let difference = pair.case(seed, case, &mut ran).map_err(|e| format!("--seed {seed} --case {case}: {e}"))?;
                        found.extend(difference);
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("a worker panicked".to_owned()))).collect()
    });
    let (mut found, mut totals) = (Vec::new(), Totals::default());
    for r in results {
        let (f, t) = r?;
        found.extend(f);
        totals.statements += t.statements;
        totals.succeeded += t.succeeded;
    }
    found.sort_by_key(|d| d.case);
    Ok((found, totals))
}

/// A bug the list names. A difference is this bug when every pattern it has matches.
struct Known {
    line: usize,
    /// `#ISSUE what differs`.
    title: String,
    sql: Option<Regex>,
    postgres: Option<Regex>,
    pgmem: Option<Regex>,
    /// Matches at least one of the two answers.
    either: Option<Regex>,
}

impl Known {
    fn covers(&self, sql: &str, postgres: &str, pgmem: &str) -> bool {
        let fits = |pattern: &Option<Regex>, text: &str| pattern.as_ref().is_none_or(|p| p.is_match(text));
        fits(&self.sql, sql)
            && fits(&self.postgres, postgres)
            && fits(&self.pgmem, pgmem)
            && (fits(&self.either, postgres) || fits(&self.either, pgmem))
    }
}

/// Reads the list: a `#ISSUE title` line, then indented `sql:`, `postgres:`, `pgmem:` and `either:`
/// patterns, at least two of them so that an entry can't hide unrelated bugs. `# ` starts a comment.
fn parse_known(text: &str) -> Result<Vec<Known>, String> {
    const FIELDS: &str = "expected `sql:`, `postgres:`, `pgmem:` or `either:`";
    let mut out: Vec<Known> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let bad = |what: &str| format!("{KNOWN}:{}: {what}", i + 1);
        if line.trim().is_empty() || line.starts_with("# ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            let issue = rest.split(' ').next().unwrap_or("");
            if issue.parse::<u32>().is_err() || rest.len() == issue.len() {
                return Err(bad("expected `#ISSUE what differs`"));
            }
            out.push(Known { line: i + 1, title: line.to_owned(), sql: None, postgres: None, pgmem: None, either: None });
            continue;
        }
        let entry = out.last_mut().ok_or_else(|| bad("a pattern before the first `#ISSUE` line"))?;
        let (field, pattern) = line.trim().split_once(": ").ok_or_else(|| bad(FIELDS))?;
        let slot = match field {
            "sql" => &mut entry.sql,
            "postgres" => &mut entry.postgres,
            "pgmem" => &mut entry.pgmem,
            "either" => &mut entry.either,
            _ => return Err(bad(FIELDS)),
        };
        if slot.replace(Regex::new(pattern).map_err(|e| bad(&e.to_string()))?).is_some() {
            return Err(bad("a second pattern of one kind"));
        }
    }
    for k in &out {
        if [&k.sql, &k.postgres, &k.pgmem, &k.either].into_iter().flatten().count() < 2 {
            return Err(format!("{KNOWN}:{}: {} needs two patterns", k.line, k.title));
        }
    }
    Ok(out)
}

pub struct Options {
    pub seed: Option<u64>,
    pub cases: Option<u64>,
    /// Run just this one.
    pub case: Option<u64>,
    pub verbose: bool,
}

/// Compares pgmem with `reference`; true if there is nothing to act on.
pub fn run(reference: &Target, root: &Path, options: &Options) -> Result<bool, String> {
    let seed = options.seed.unwrap_or(DEFAULT_SEED);
    let cases = match options.case {
        Some(n) => n..n.checked_add(1).ok_or("--case is too large")?,
        None => 0..options.cases.unwrap_or(DEFAULT_CASES),
    };
    // Another seed or size need not reach every known bug.
    let all_expected = seed == DEFAULT_SEED && cases == (0..DEFAULT_CASES);
    let path = root.join(KNOWN);
    let known = parse_known(&std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?)?;
    println!("generated statements: --seed {seed}, cases {}..{}", cases.start, cases.end);
    let (differences, totals) = compare(reference, seed, cases, &known, options.verbose)?;
    let mut hits = vec![0_usize; known.len()];
    let mut new = 0;
    for d in &differences {
        match d.known {
            Some(k) => hits[k] += 1,
            None => new += 1,
        }
        if d.known.is_none() || options.verbose {
            print!("{}", d.render(seed));
        }
    }
    println!(
        "{} statements ran, {} succeeded on PostgreSQL; {} cases found a known difference, {new} a new one",
        totals.statements,
        totals.succeeded,
        differences.len() - new
    );
    let stale: Vec<&Known> = known.iter().zip(&hits).filter(|(_, n)| all_expected && **n == 0).map(|(k, _)| k).collect();
    for (k, n) in known.iter().zip(&hits) {
        println!("{n:6}  {}", k.title);
    }
    for k in &stale {
        println!("NO LONGER DIFFERS {KNOWN}:{}: {}", k.line, k.title);
    }
    if new > 0 {
        println!("{new} new difference(s): fix pgmem, or file an issue and add it to conformance/{KNOWN}");
    }
    if !stale.is_empty() {
        println!("{} entries match nothing any more: delete them from conformance/{KNOWN}", stale.len());
    }
    Ok(new == 0 && stale.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(columns: &str, rows: &[&str]) -> Answer {
        let rows: Vec<String> = rows.iter().map(|r| (*r).to_owned()).collect();
        Answer { count: Some(rows.len() as u64), expect: Expect::Rows { sort: true, columns: columns.to_owned(), rows } }
    }

    fn error(code: &str, message: &str) -> Answer {
        Answer { expect: Expect::Error { code: code.to_owned(), message: Some(message.to_owned()) }, count: None }
    }

    #[test]
    fn any_part_of_an_answer_can_differ() {
        let a = rows("a:int4", &["1", "2"]);
        assert!(a.matches(&rows("a:int4", &["2", "1"])));
        assert!(!a.matches(&rows("a:int8", &["1", "2"])));
        assert!(!a.matches(&rows("b:int4", &["1", "2"])));
        assert!(!a.matches(&rows("a:int4", &["1", "3"])));
        assert!(!error("22012", "division by zero").matches(&error("22003", "division by zero")));
        assert!(!error("22012", "division by zero").matches(&error("22012", "Division by zero")));
        let ok = |n| Answer { expect: Expect::Ok, count: Some(n) };
        assert!(!ok(1).matches(&ok(2)));
    }

    #[test]
    fn patterns_see_only_what_differs() {
        let (want, got) = contrast(&rows("a:text", &["x", "same", "same"]), &rows("a:text", &["same", "y", "z"]));
        assert_eq!(want, "3 rows\n    x\n    same");
        assert_eq!(got, "3 rows\n    y\n    z");
        let (want, _) = contrast(&rows("a:text", &["x", "y"]), &rows("a:text", &["y", "x"]));
        assert_eq!(want, "2 rows, in another order");
        // Of the columns only those that differ, by position.
        let (want, got) = contrast(&rows("s:text | n:int4 | b:bool", &["x"]), &rows("s:text | n:int8 | b:bool", &["x"]));
        assert_eq!((want.as_str(), got.as_str()), ("1 rows\n    n:int4", "1 rows\n    n:int8"));
        let (want, got) = contrast(&rows("a:text | b:text", &[]), &rows("a:text", &[]));
        assert_eq!((want.as_str(), got.as_str()), ("0 rows\n    a:text | b:text", "0 rows\n    a:text"));
    }

    #[test]
    fn the_list_is_checked_and_every_pattern_must_match() {
        let list = "# comment\n\n#7 chr of a negative number\n  sql: chr\n  postgres: ^error 22023\n  pgmem: ^error 54000\n";
        let known = parse_known(list).expect("parse");
        assert_eq!((known.len(), known[0].line), (1, 3));
        assert!(known[0].covers("SELECT chr(-1)", "error 22023 x", "error 54000 y"));
        assert!(!known[0].covers("SELECT ascii('a')", "error 22023 x", "error 54000 y"));
        assert!(!known[0].covers("SELECT chr(-1)", "error 22023 x", "1 rows"));
        let either = parse_known("#7 one side shows it\n  sql: x\n  either: \\[\\]\n").expect("parse");
        assert!(either[0].covers("x", "1 rows\n []", "1 rows\n 1") && either[0].covers("x", "1 rows\n 1", "1 rows\n []"));
        assert!(!either[0].covers("x", "1 rows\n 1", "1 rows\n 2"));
        for bad in [
            "#? no issue\n  sql: a\n  pgmem: b\n",
            "#7\n  sql: a\n  pgmem: b\n",
            "  sql: before an entry\n",
            "#7 one pattern hides too much\n  pgmem: ^error\n",
            "#7 bad pattern\n  sql: (\n  pgmem: b\n",
            "#7 two of a kind\n  sql: a\n  sql: b\n",
            "#7 unknown\n  mysql: a\n  pgmem: b\n",
        ] {
            assert!(parse_known(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn the_committed_list_parses() {
        let text = include_str!("../../../conformance/known_differences.txt");
        assert!(!parse_known(text).expect("parse").is_empty());
    }

    /// Differences that resemble a listed bug but are others: no entry may take them.
    #[test]
    fn the_committed_list_does_not_take_other_bugs() {
        let known = parse_known(include_str!("../../../conformance/known_differences.txt")).expect("parse");
        let entry = |sql: &str, want: &Answer, got: &Answer| {
            let (postgres, pgmem) = contrast(want, got);
            known.iter().find(|k| k.covers(sql, &postgres, &pgmem)).map(|k| k.title.as_str())
        };
        let panicked = error("(client)", "connection closed");
        let one = rows("a:int4", &["1"]);
        for sql in ["SELECT ('-infinity'::date - 331) FROM t x", "SELECT initcap(x.s) FROM t x", "UPDATE g SET a = 1 / 0"] {
            assert_eq!(entry(sql, &one, &panicked), None);
        }

        let (yes, no) = (rows("j:jsonb", &["1"]), rows("j:jsonb", &[]));
        assert!(entry("SELECT x.j FROM t x WHERE (x.j < '[]'::jsonb)", &yes, &no).is_some_and(|t| t.starts_with("#465")));
        assert_eq!(entry("SELECT x.j FROM t x WHERE (x.j @> '[]'::jsonb)", &yes, &no), None);
        assert_eq!(entry("SELECT jsonb_strip_nulls(x.j) FROM t x", &yes, &no), None);

        // PostgreSQL's LIMIT can leave out the empty array that pgmem sorts first.
        let (cut, first) = (rows("j:jsonb", &["1.50"]), rows("j:jsonb", &["[]"]));
        assert!(entry("SELECT x.j FROM t x ORDER BY 1, (x.j)::text LIMIT 1", &cut, &first).is_some_and(|t| t.starts_with("#465")));
        assert_eq!(entry("SELECT x.j FROM t x ORDER BY 1, (x.j)::text LIMIT 1", &cut, &rows("j:jsonb", &["2"])), None);

        // Or keep it, where pgmem's leaves it out.
        let sql = "SELECT x.j FROM t x ORDER BY 1 DESC, (COALESCE(x.j, '1.50'::jsonb))::text LIMIT 1";
        assert!(entry(sql, &first, &cut).is_some_and(|t| t.starts_with("#465")));
        assert_eq!(entry(sql, &rows("j:jsonb", &["2"]), &cut), None);
        // An error or a crash is another bug, whatever rows PostgreSQL has.
        let sorted = "SELECT x.j FROM t x ORDER BY 1, (x.j)::text";
        assert_eq!(entry(sorted, &first, &panicked), None);
        assert_eq!(entry(sorted, &first, &error("0A000", "not supported")), None);
        // A sort of something else, and conditions that compare no jsonb.
        assert_eq!(entry("SELECT x.arr::text FROM t x ORDER BY 1, (x.n)::text LIMIT 1", &first, &cut), None);
        let ok = |n| Answer { expect: Expect::Ok, count: Some(n) };
        assert_eq!(entry("DELETE FROM t WHERE (arr > '{}'::integer[])", &ok(0), &ok(5)), None);
        assert_eq!(entry("DELETE FROM t WHERE (id BETWEEN 1 AND 2)", &ok(0), &ok(5)), None);
        assert!(entry("DELETE FROM t WHERE (jsonb_strip_nulls('[]'::jsonb) > to_jsonb(d))", &ok(0), &ok(5)).is_some());

        // Bugs that were listed once, and are fixed.
        let typed = |columns: &str| rows(columns, &["x | 1"]);
        assert_eq!(entry("SELECT max(x.note), x.id FROM c x", &typed("max:text | id:int4"), &typed("max:varchar | id:int4")), None);
        let (unique, null) = (error("23505", "duplicate key value"), error("23502", "null value in column \"id\""));
        assert_eq!(entry("UPDATE u SET id = a", &unique, &null), None);
        assert_eq!(entry("SELECT 1 / 0 FROM t x", &error("22012", "division by zero"), &rows("a:int4", &[])), None);
    }

    /// pgmem against itself: a difference is a statement without one right answer, or a run
    /// that can't be repeated.
    #[test]
    fn pgmem_agrees_with_itself() {
        let (differences, totals) = compare(&Target::Pgmem, DEFAULT_SEED, 0..40, &[], false).expect("compare");
        let shown: Vec<String> = differences.iter().map(|d| d.render(DEFAULT_SEED)).collect();
        assert!(shown.is_empty(), "{}", shown.join("\n"));
        assert!(totals.succeeded * 10 > totals.statements * 7, "{} of {} succeeded", totals.succeeded, totals.statements);
    }

    #[test]
    fn a_difference_is_reduced_to_what_it_needs() {
        // Two pgmem servers that differ in one setting, which only the last statement reads.
        let open = || Session::open(&Target::Pgmem).expect("open");
        let mut pair = Pair { known: &[], reduce_known: false, reference: open(), pgmem: open() };
        pair.pgmem.client.batch_execute("SET timezone = 'Asia/Tokyo'").expect("set");
        let s = |sql: &str| Statement { sql: sql.to_owned(), ordered: false };
        let script = vec![
            s("CREATE TABLE a (t timestamptz)"),
            s("CREATE TABLE b (i int)"),
            s("INSERT INTO b VALUES (1)"),
            s("INSERT INTO a VALUES ('2024-01-01 00:00:00+00')"),
            s("SELECT t FROM a"),
        ];
        let d = pair.reduce(3, script, true).expect("reduce").expect("differs");
        let kept: Vec<&str> = d.script.iter().map(|(s, _)| s.sql.as_str()).collect();
        assert_eq!(kept, ["CREATE TABLE a (t timestamptz)", "INSERT INTO a VALUES ('2024-01-01 00:00:00+00')", "SELECT t FROM a"]);
        assert!(!d.transaction);
        let shown = d.render(9);
        assert!(shown.starts_with("DIFFERENCE --seed 9 --case 3\n  SELECT t FROM a\n"), "{shown}");
        // The records are ready for the corpus, with the reference's answer.
        assert!(shown.ends_with("query rowsort\nSELECT t FROM a\n----\nt:timestamptz\n2024-01-01 00:00:00+00\n\n"), "{shown}");
    }
}
