//! Runs a compiled Snowball program on a word, as the C code the Snowball compiler generates
//! does (`runtime/utilities.c`).

use super::compile::{Command, Int, Program, Relation, Str};
use pgmem_types::{SqlError, SqlResult, stack};

/// Why a program stopped before its end.
enum Stop {
    /// A slice that is not in the word: the word stays as it is then.
    BadSlice,
    Error(SqlError),
}

type Signal = Result<bool, Stop>;

struct Machine<'p> {
    program: &'p Program,
    word: Vec<u8>,
    cursor: usize,
    /// The part of the word the cursor moves in.
    start: usize,
    limit: usize,
    /// The slice: `[` and `]`.
    slice_start: usize,
    slice_end: usize,
    backward: bool,
    integers: Vec<i64>,
    booleans: Vec<bool>,
    strings: Vec<Vec<u8>>,
    /// The action each `among` found last.
    found: Vec<Option<usize>>,
}

/// The stem of a word.
pub fn stem(program: &Program, word: &str) -> SqlResult<String> {
    let mut m = Machine {
        program,
        word: word.as_bytes().to_vec(),
        cursor: 0,
        start: 0,
        limit: word.len(),
        slice_start: 0,
        slice_end: 0,
        backward: false,
        integers: vec![0; program.integers],
        booleans: vec![false; program.booleans],
        strings: vec![Vec::new(); program.strings],
        found: vec![None; program.among_tables.len()],
    };
    if let Err(Stop::Error(e)) = m.call(program.entry) {
        return Err(e);
    }
    m.word.truncate(m.limit);
    String::from_utf8(m.word).map_err(|_| SqlError::internal("stemmer broke a character"))
}

fn is_continuation(b: u8) -> bool {
    b & 0xC0 == 0x80
}

fn length(word: &[u8]) -> i64 {
    int(word.iter().filter(|b| !is_continuation(**b)).count())
}

fn int(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn math(l: i64, op: char, r: i64) -> i64 {
    match op {
        '+' => l.saturating_add(r),
        '-' => l.saturating_sub(r),
        '*' => l.saturating_mul(r),
        '/' => l.checked_div(r).unwrap_or(0),
        _ => r,
    }
}

impl<'p> Machine<'p> {
    fn call(&mut self, routine: usize) -> Signal {
        stack::check().map_err(Stop::Error)?;
        let program = self.program;
        self.run(&program.routines[routine])
    }

    /// Where the cursor is, in a way that survives changes behind it: from the end when going
    /// backwards.
    fn mark(&self) -> usize {
        if self.backward { self.limit.saturating_sub(self.cursor) } else { self.cursor }
    }

    fn back_to(&mut self, mark: usize) {
        self.cursor = if self.backward { self.limit.saturating_sub(mark) } else { mark };
    }

    fn at_limit(&self) -> bool {
        if self.backward { self.cursor <= self.start } else { self.cursor >= self.limit }
    }

    /// The character next to the cursor, and where the cursor is after it.
    fn char(&self) -> Option<(char, usize)> {
        if self.at_limit() {
            return None;
        }
        let c = self.cursor;
        let (from, to) = if self.backward {
            ((self.start..c).rev().find(|i| !is_continuation(self.word[*i])).unwrap_or(self.start), c)
        } else {
            (c, (c + 1..self.limit).find(|i| !is_continuation(self.word[*i])).unwrap_or(self.limit))
        };
        let char = std::str::from_utf8(&self.word[from..to]).ok().and_then(|s| s.chars().next()).unwrap_or(char::REPLACEMENT_CHARACTER);
        Some((char, if self.backward { from } else { to }))
    }

    fn next(&mut self) -> bool {
        match self.char() {
            Some((_, after)) => {
                self.cursor = after;
                true
            }
            None => false,
        }
    }

    /// Where the cursor is after `len` bytes, if there are so many, and those bytes.
    fn ahead(&self, len: usize) -> Option<(&[u8], usize)> {
        if self.backward {
            let from = self.cursor.checked_sub(len).filter(|f| *f >= self.start)?;
            Some((&self.word[from..self.cursor], from))
        } else {
            let to = self.cursor + len;
            (to <= self.limit).then(|| (&self.word[self.cursor..to], to))
        }
    }

    fn matches(&mut self, s: &[u8]) -> bool {
        let after = self.ahead(s.len()).filter(|(there, _)| *there == s).map(|(_, after)| after);
        self.cursor = after.unwrap_or(self.cursor);
        after.is_some()
    }

    fn text(&self, s: &Str) -> Vec<u8> {
        match s {
            Str::Literal(s) => s.clone(),
            Str::Var(v) => self.strings[*v].clone(),
        }
    }

    /// `replace_s`: puts text in place of a part of the word, and moves the cursor with it.
    fn replace(&mut self, from: usize, to: usize, s: &[u8]) {
        self.word.splice(from..to, s.iter().copied());
        let moved = |at: usize| at + s.len() - (to - from);
        self.limit = moved(self.limit);
        if self.cursor >= to {
            self.cursor = moved(self.cursor);
        } else if self.cursor > from && s.len() != to - from {
            self.cursor = from;
        }
    }

    fn slice(&self) -> Result<std::ops::Range<usize>, Stop> {
        if self.slice_start > self.slice_end || self.slice_end > self.limit {
            Err(Stop::BadSlice)
        } else {
            Ok(self.slice_start..self.slice_end)
        }
    }

    fn slice_from(&mut self, s: &[u8]) -> Signal {
        let slice = self.slice()?;
        self.replace(slice.start, slice.end, s);
        Ok(true)
    }

    fn integer(&self, e: &Int) -> i64 {
        match e {
            Int::Const(n) => *n,
            Int::Var(v) => self.integers[*v],
            Int::Cursor => int(self.cursor),
            Int::Limit => int(if self.backward { self.start } else { self.limit }),
            Int::Len => length(&self.word),
            Int::Size => int(self.word.len()),
            Int::LenOf(v) => length(&self.strings[*v]),
            Int::SizeOf(v) => int(self.strings[*v].len()),
            Int::Neg(e) => -self.integer(e),
            Int::Math(l, op, r) => math(self.integer(l), *op, self.integer(r)),
        }
    }

    /// Moves to a position, which must be ahead and in reach.
    fn move_to(&mut self, to: i64) -> bool {
        let Ok(to) = usize::try_from(to) else { return false };
        let ahead = if self.backward { to <= self.cursor } else { to >= self.cursor && to <= self.word.len() };
        if ahead {
            self.cursor = to;
        }
        ahead
    }

    /// Runs a command until it fails, and leaves the cursor where it last succeeded.
    fn repeat(&mut self, c: &'p Command) -> Result<i64, Stop> {
        let mut times = 0;
        loop {
            let mark = self.mark();
            if !self.run(c)? {
                self.back_to(mark);
                return Ok(times);
            }
            times += 1;
        }
    }

    /// Finds the longest string of an `among` whose condition holds.
    fn find(&mut self, index: usize) -> Signal {
        let among = &self.program.among_tables[index];
        let from = self.cursor;
        for len in &among.lengths {
            self.cursor = from;
            let Some((case, after)) = self.ahead(*len).and_then(|(s, after)| Some((*among.cases.get(s)?, after))) else { continue };
            self.cursor = after;
            if let Some(condition) = case.condition {
                let holds = self.call(condition)?;
                self.cursor = after;
                if !holds {
                    continue;
                }
            }
            self.found[index] = case.action;
            return Ok(true);
        }
        Ok(false)
    }

    /// Runs a command: one that runs others here, the rest in [`Machine::step`].
    fn run(&mut self, c: &'p Command) -> Signal {
        use Command as C;
        match c {
            C::Seq(list) => {
                for c in list {
                    if !self.run(c)? {
                        return Ok(false);
                    }
                }
            }
            C::And(list) => {
                let mark = self.mark();
                for (i, c) in list.iter().enumerate() {
                    if i > 0 {
                        self.back_to(mark);
                    }
                    if !self.run(c)? {
                        return Ok(false);
                    }
                }
            }
            C::Or(list) => {
                let mark = self.mark();
                for c in list {
                    self.back_to(mark);
                    if self.run(c)? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            C::Not(inner) | C::Try(inner) | C::Test(inner) | C::Do(inner) | C::Fail(inner) => return self.guard(c, inner),
            C::Goto(inner) => return self.go(inner, false),
            C::GoPast(inner) => return self.go(inner, true),
            C::Repeat(c) => {
                self.repeat(c)?;
            }
            C::Loop(times, c) => {
                for _ in 0..self.integer(times) {
                    if !self.run(c)? {
                        return Ok(false);
                    }
                }
            }
            C::AtLeast(times, c) => {
                let times = self.integer(times);
                return Ok(self.repeat(c)? >= times);
            }
            C::Backwards(c) => {
                (self.start, self.cursor, self.backward) = (self.cursor, self.limit, true);
                let signal = self.run(c);
                self.backward = false;
                if !signal? {
                    return Ok(false);
                }
                self.cursor = self.start;
            }
            C::SetLimit(to, c) => return self.set_limit(to, c),
            C::Call(routine) => return self.call(*routine),
            C::Substring(among) => return self.find(*among),
            C::Among(index) => {
                let among = &self.program.among_tables[*index];
                let action = self.found[*index];
                if let Some(starter) = &among.starter
                    && !self.run(starter)?
                {
                    return Ok(false);
                }
                return action.map_or(Ok(true), |a| self.run(&among.actions[a]));
            }
            _ => return self.step(c),
        }
        Ok(true)
    }

    /// Runs the command inside a `not`, `try`, `test`, `do` or `fail`.
    fn guard(&mut self, c: &Command, inner: &'p Command) -> Signal {
        let mark = self.mark();
        let signal = self.run(inner)?;
        // Whether the cursor goes back, and the signal.
        let (back, signal) = match c {
            Command::Not(_) => (!signal, !signal),
            Command::Try(_) => (!signal, true),
            Command::Test(_) => (signal, signal),
            Command::Do(_) => (true, true),
            _ => (false, false),
        };
        if back {
            self.back_to(mark);
        }
        Ok(signal)
    }

    /// Moves to where a command succeeds, or past what it matches there.
    fn go(&mut self, c: &'p Command, past: bool) -> Signal {
        loop {
            let mark = self.mark();
            let found = self.run(c)?;
            if !(found && past) {
                self.back_to(mark);
            }
            if found || !self.next() {
                return Ok(found);
            }
        }
    }

    /// Runs a command that tests something or moves the cursor.
    fn step(&mut self, c: &Command) -> Signal {
        use Command as C;
        match c {
            C::Hop(n) => {
                let n = self.integer(n);
                for _ in 0..n {
                    if !self.next() {
                        return Ok(false);
                    }
                }
                return Ok(n >= 0);
            }
            C::Next => return Ok(self.next()),
            C::ToMark(at) => {
                let at = self.integer(at);
                return Ok(self.move_to(at));
            }
            C::AtMark(at) => return Ok(int(self.cursor) == self.integer(at)),
            C::SetMark(v) => self.integers[*v] = int(self.cursor),
            C::ToLimit => self.cursor = if self.backward { self.start } else { self.limit },
            C::AtLimit => return Ok(self.at_limit()),
            C::Match(Str::Literal(s)) => return Ok(self.matches(s)),
            C::Match(s) => {
                let s = self.text(s);
                return Ok(self.matches(&s));
            }
            C::Bool(v) => return Ok(self.booleans[*v]),
            C::Grouping(g, outside) => {
                let program = self.program;
                let found = self.char().filter(|(c, _)| program.groupings[*g].contains(c) != *outside);
                self.cursor = found.map_or(self.cursor, |(_, after)| after);
                return Ok(found.is_some());
            }
            C::Compare(l, relation, r) => {
                let (l, r) = (self.integer(l), self.integer(r));
                return Ok(match relation {
                    Relation::Eq => l == r,
                    Relation::Ne => l != r,
                    Relation::Lt => l < r,
                    Relation::Le => l <= r,
                    Relation::Gt => l > r,
                    Relation::Ge => l >= r,
                });
            }
            C::Signal(s) => return Ok(*s),
            _ => return self.change(c),
        }
        Ok(true)
    }

    /// Runs a command that changes the word or a variable.
    fn change(&mut self, c: &Command) -> Signal {
        use Command as C;
        match c {
            C::LeftSlice if self.backward => self.slice_end = self.cursor,
            C::RightSlice if !self.backward => self.slice_end = self.cursor,
            C::LeftSlice | C::RightSlice => self.slice_start = self.cursor,
            C::Delete => return self.slice_from(&[]),
            C::SliceFrom(s) => {
                let s = self.text(s);
                return self.slice_from(&s);
            }
            C::SliceTo(v) => self.strings[*v] = self.word[self.slice()?].to_vec(),
            C::AssignTo(v) => self.strings[*v] = self.word[..self.limit].to_vec(),
            C::Insert(s, before) => {
                let (s, at) = (self.text(s), self.cursor);
                self.replace(at, at, &s);
                for mark in [&mut self.slice_start, &mut self.slice_end] {
                    *mark += if at <= *mark { s.len() } else { 0 };
                }
                if *before == self.backward {
                    self.cursor = at;
                }
            }
            C::SetBool(v, to) => self.booleans[*v] = *to,
            C::Set(v, op, e) => self.integers[*v] = math(self.integers[*v], *op, self.integer(e)),
            _ => return Err(Stop::Error(SqlError::internal("unexpected Snowball command"))),
        }
        Ok(true)
    }

    /// Runs a command with the limit where another command moves the cursor.
    fn set_limit(&mut self, to: &'p Command, c: &'p Command) -> Signal {
        let mark = self.mark();
        if !self.run(to)? {
            return Ok(false);
        }
        if self.backward {
            let start = std::mem::replace(&mut self.start, self.cursor);
            self.back_to(mark);
            let signal = self.run(c);
            self.start = start;
            signal
        } else {
            let after = self.limit - self.cursor;
            self.limit = self.cursor;
            self.back_to(mark);
            let signal = self.run(c);
            self.limit += after;
            signal
        }
    }
}
