//! Reads a Snowball program (<https://snowballstem.org/compiler/snowman.html>) into the tree
//! that `run.rs` runs. It covers what the algorithms in `algorithms/` use.

use std::collections::{BTreeSet, HashMap};

/// An integer expression.
#[derive(Debug)]
pub enum Int {
    Const(i64),
    Var(usize),
    Cursor,
    Limit,
    /// The word's length in characters, and in bytes.
    Len,
    Size,
    LenOf(usize),
    SizeOf(usize),
    Neg(Box<Int>),
    Math(Box<Int>, char, Box<Int>),
}

/// A string: a literal, or a variable.
#[derive(Debug)]
pub enum Str {
    Literal(Vec<u8>),
    Var(usize),
}

#[derive(Clone, Copy, Debug)]
pub enum Relation {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A command: it signals success or failure, and may move the cursor and change the word.
#[derive(Debug)]
pub enum Command {
    Seq(Vec<Command>),
    And(Vec<Command>),
    Or(Vec<Command>),
    Not(Box<Command>),
    Try(Box<Command>),
    Test(Box<Command>),
    Do(Box<Command>),
    Fail(Box<Command>),
    Goto(Box<Command>),
    GoPast(Box<Command>),
    Repeat(Box<Command>),
    Loop(Int, Box<Command>),
    AtLeast(Int, Box<Command>),
    Backwards(Box<Command>),
    SetLimit(Box<Command>, Box<Command>),
    Hop(Int),
    Next,
    ToMark(Int),
    AtMark(Int),
    SetMark(usize),
    ToLimit,
    AtLimit,
    LeftSlice,
    RightSlice,
    Delete,
    SliceFrom(Str),
    SliceTo(usize),
    AssignTo(usize),
    /// Text put in at the cursor, before (`true`) or after it.
    Insert(Str, bool),
    Match(Str),
    Call(usize),
    Bool(usize),
    SetBool(usize, bool),
    /// A character in the grouping, or (`true`) one outside it.
    Grouping(usize, bool),
    /// `$x = ...`, `$x += ...`; the operator is `=` or the arithmetic one.
    Set(usize, char, Int),
    Compare(Int, Relation, Int),
    /// Finds the longest string of an `among` at the cursor.
    Substring(usize),
    /// Runs the commands of the string that [`Command::Substring`] found.
    Among(usize),
    Signal(bool),
}

/// The strings of an `among`.
#[derive(Debug, Default)]
pub struct Among {
    pub cases: HashMap<Vec<u8>, Case>,
    /// The lengths of the strings, longest first.
    pub lengths: Vec<usize>,
    /// What runs before the string's own commands.
    pub starter: Option<Command>,
    pub actions: Vec<Command>,
}

#[derive(Clone, Copy, Debug)]
pub struct Case {
    /// The index of its commands in `actions`.
    pub action: Option<usize>,
    /// A routine that must succeed for the string to match.
    pub condition: Option<usize>,
}

#[derive(Debug, Default)]
pub struct Program {
    pub routines: Vec<Command>,
    pub groupings: Vec<BTreeSet<char>>,
    pub among_tables: Vec<Among>,
    pub integers: usize,
    pub booleans: usize,
    pub strings: usize,
    /// The routine `stem`.
    pub entry: usize,
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(String),
    Symbol(&'static str),
    Number(i64),
    Literal(Vec<u8>),
}

type Result<T> = std::result::Result<T, String>;

/// The symbols, longer ones first.
const SYMBOLS: &[&str] = &[
    "!=", "*=", "+=", "-=", "->", "/=", "<+", "<-", "<=", "==", "=>", ">=", "$", "(", ")", "*", "+", "-", "/", "<", "=", ">", "?", "[", "]",
];

const KEYWORDS: &[&str] = &[
    "among",
    "and",
    "as",
    "atleast",
    "atlimit",
    "atmark",
    "attach",
    "backwardmode",
    "backwards",
    "booleans",
    "cursor",
    "define",
    "delete",
    "do",
    "externals",
    "fail",
    "false",
    "for",
    "gopast",
    "goto",
    "groupings",
    "hop",
    "insert",
    "integers",
    "len",
    "lenof",
    "limit",
    "loop",
    "maxint",
    "minint",
    "next",
    "non",
    "not",
    "or",
    "repeat",
    "reverse",
    "routines",
    "set",
    "setlimit",
    "setmark",
    "size",
    "sizeof",
    "strings",
    "substring",
    "test",
    "tolimit",
    "tomark",
    "true",
    "try",
    "unset",
];

struct Lexer<'a> {
    rest: &'a str,
    escapes: Option<(char, char)>,
    macros: HashMap<String, Vec<u8>>,
}

impl<'a> Lexer<'a> {
    fn skip_space(&mut self) -> Result<()> {
        loop {
            self.rest = self.rest.trim_start();
            if let Some(r) = self.rest.strip_prefix("//") {
                self.rest = r.split_once('\n').map_or("", |(_, r)| r);
            } else if let Some(r) = self.rest.strip_prefix("/*") {
                self.rest = r.split_once("*/").ok_or("comment not terminated")?.1;
            } else {
                return Ok(());
            }
        }
    }

    /// The next characters up to a space.
    fn chars(&mut self) -> &'a str {
        self.rest = self.rest.trim_start();
        let (word, rest) = self.rest.split_at(self.rest.find(char::is_whitespace).unwrap_or(self.rest.len()));
        self.rest = rest;
        word
    }

    /// The rest of a string after its opening quote.
    fn literal(&mut self) -> Result<Vec<u8>> {
        let mut out = String::new();
        let mut bytes = Vec::new();
        loop {
            let c = self.rest.chars().next().ok_or("string not terminated")?;
            self.rest = &self.rest[c.len_utf8()..];
            match self.escapes {
                Some((start, end)) if c == start => {
                    let (name, rest) = self.rest.split_once(end).ok_or("string escape not terminated")?;
                    self.rest = rest;
                    bytes.append(&mut std::mem::take(&mut out).into_bytes());
                    if name.contains('\n') {
                        // Only a line break: the string goes on.
                    } else if let Some(m) = self.macros.get(name) {
                        bytes.extend_from_slice(m);
                    } else if name == "'" || name.chars().eq([start]) {
                        out.push_str(name);
                    } else {
                        let code = name.strip_prefix("U+").ok_or_else(|| format!("string macro '{name}' undeclared"))?;
                        out.push(hex_char(code)?);
                    }
                }
                _ if c == '\'' => {
                    bytes.append(&mut out.into_bytes());
                    return Ok(bytes);
                }
                _ => out.push(c),
            }
        }
    }

    fn string(&mut self) -> Result<Vec<u8>> {
        self.skip_space()?;
        self.rest = self.rest.strip_prefix('\'').ok_or("string expected")?;
        self.literal()
    }

    fn string_def(&mut self) -> Result<()> {
        let name = self.chars().to_owned();
        self.skip_space()?;
        let radix = [("hex", 16), ("decimal", 10)].into_iter().find_map(|(word, radix)| {
            self.rest = self.rest.strip_prefix(word)?;
            Some(radix)
        });
        let mut value = self.string()?;
        if let Some(radix) = radix {
            let text = String::from_utf8(value).map_err(|e| e.to_string())?;
            let char = |n: &str| u32::from_str_radix(n, radix).ok().and_then(char::from_u32).ok_or_else(|| format!("bad character {n}"));
            value = text.split_whitespace().map(char).collect::<Result<String>>()?.into_bytes();
        }
        self.macros.insert(name, value);
        Ok(())
    }

    fn next(&mut self) -> Result<Option<Token>> {
        loop {
            self.skip_space()?;
            let Some(c) = self.rest.chars().next() else { return Ok(None) };
            if c == '\'' {
                return self.string().map(|s| Some(Token::Literal(s)));
            }
            if c.is_ascii_alphanumeric() {
                let end = self.rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(self.rest.len());
                let end = if c.is_ascii_digit() { self.rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(end) } else { end };
                let (word, rest) = self.rest.split_at(end);
                self.rest = rest;
                match word {
                    "stringescapes" => {
                        self.skip_space()?;
                        let mut chars = self.rest.chars().filter(|c| !c.is_whitespace());
                        self.escapes = Some((chars.next().ok_or("stringescapes")?, chars.next().ok_or("stringescapes")?));
                        let end = self.escapes.and_then(|(_, e)| self.rest.find(e).map(|i| i + e.len_utf8())).ok_or("stringescapes")?;
                        self.rest = &self.rest[end..];
                    }
                    "stringdef" => self.string_def()?,
                    _ if c.is_ascii_digit() => return word.parse().map(|n| Some(Token::Number(n))).map_err(|e| e.to_string()),
                    _ => return Ok(Some(Token::Word(word.to_owned()))),
                }
                continue;
            }
            let symbol = SYMBOLS.iter().find(|s| self.rest.starts_with(**s)).ok_or_else(|| format!("'{c}' unknown"))?;
            self.rest = &self.rest[symbol.len()..];
            return Ok(Some(Token::Symbol(symbol)));
        }
    }
}

fn hex_char(code: &str) -> Result<char> {
    u32::from_str_radix(code, 16).ok().and_then(char::from_u32).ok_or_else(|| format!("bad character U+{code}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Integer,
    Boolean,
    String,
    Routine,
    Grouping,
}

struct Compiler {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token>>,
    names: HashMap<String, (Kind, usize)>,
    program: Program,
    /// The `substring` whose `among` has not come yet.
    substring: Option<usize>,
    /// Which routines are defined.
    defined: Vec<Option<Command>>,
}

/// Compiles a program.
pub fn compile(source: &str) -> Result<Program> {
    let mut lexer = Lexer { rest: source, escapes: None, macros: HashMap::new() };
    let mut tokens = Vec::new();
    while let Some(t) = lexer.next()? {
        tokens.push(t);
    }
    let mut c = Compiler {
        tokens: tokens.into_iter().peekable(),
        names: HashMap::new(),
        program: Program::default(),
        substring: None,
        defined: Vec::new(),
    };
    while c.tokens.peek().is_some() {
        c.declaration()?;
    }
    c.program.entry = c.name("stem", Kind::Routine)?;
    c.program.routines = c.defined.into_iter().map(|r| r.ok_or("routine not defined")).collect::<std::result::Result<_, _>>()?;
    Ok(c.program)
}

impl Compiler {
    fn next(&mut self) -> Result<Token> {
        self.tokens.next().ok_or_else(|| "unexpected end".to_owned())
    }

    fn eat(&mut self, symbol: &str) -> bool {
        self.tokens.next_if(|t| matches!(t, Token::Symbol(s) if *s == symbol)).is_some()
    }

    fn eat_word(&mut self, word: &str) -> bool {
        self.tokens.next_if(|t| matches!(t, Token::Word(w) if w == word)).is_some()
    }

    fn expect(&mut self, symbol: &str) -> Result<()> {
        if self.eat(symbol) { Ok(()) } else { Err(format!("{symbol} expected, not {:?}", self.tokens.peek())) }
    }

    fn word(&mut self) -> Result<String> {
        match self.next()? {
            Token::Word(w) => Ok(w),
            t => Err(format!("name expected, not {t:?}")),
        }
    }

    fn name(&self, name: &str, kind: Kind) -> Result<usize> {
        match self.names.get(name) {
            Some((k, i)) if *k == kind => Ok(*i),
            _ => Err(format!("{name} is not a declared {kind:?}")),
        }
    }

    fn named(&mut self, kind: Kind) -> Result<usize> {
        let word = self.word()?;
        self.name(&word, kind)
    }

    /// Whether a word is a command or an operand, not a name the program declares.
    fn is_keyword(&self, word: &str) -> bool {
        KEYWORDS.contains(&word) && !self.names.contains_key(word)
    }

    fn declaration(&mut self) -> Result<()> {
        let word = self.word()?;
        let kind = match word.as_str() {
            "integers" => Kind::Integer,
            "booleans" => Kind::Boolean,
            "strings" => Kind::String,
            "routines" | "externals" => Kind::Routine,
            "groupings" => Kind::Grouping,
            // The mode of a routine is the mode it is called in, so where it is defined says
            // nothing new.
            "backwardmode" => {
                self.expect("(")?;
                while !self.eat(")") {
                    self.declaration()?;
                }
                return Ok(());
            }
            "define" => return self.definition(),
            _ => return Err(format!("unexpected {word}")),
        };
        self.expect("(")?;
        while !self.eat(")") {
            let name = self.word()?;
            let p = &mut self.program;
            let next = |n: &mut usize| std::mem::replace(n, *n + 1);
            let index = match kind {
                Kind::Integer => next(&mut p.integers),
                Kind::Boolean => next(&mut p.booleans),
                Kind::String => next(&mut p.strings),
                Kind::Routine => {
                    self.defined.push(None);
                    self.defined.len() - 1
                }
                Kind::Grouping => {
                    p.groupings.push(BTreeSet::new());
                    p.groupings.len() - 1
                }
            };
            self.names.insert(name, (kind, index));
        }
        Ok(())
    }

    fn definition(&mut self) -> Result<()> {
        let name = self.word()?;
        if self.eat_word("as") {
            let routine = self.name(&name, Kind::Routine)?;
            self.defined[routine] = Some(self.command()?);
            return Ok(());
        }
        let grouping = self.name(&name, Kind::Grouping)?;
        let mut set = BTreeSet::new();
        let mut add = true;
        loop {
            let part = match self.next()? {
                Token::Literal(s) => String::from_utf8(s).map_err(|e| e.to_string())?.chars().collect(),
                Token::Word(w) => self.program.groupings[self.name(&w, Kind::Grouping)?].clone(),
                t => return Err(format!("grouping expected, not {t:?}")),
            };
            if add {
                set.extend(part);
            } else {
                set.retain(|c| !part.contains(c));
            }
            add = self.eat("+");
            if !add && !self.eat("-") {
                break;
            }
        }
        self.program.groupings[grouping] = set;
        Ok(())
    }

    /// The commands up to a closing parenthesis.
    fn list(&mut self) -> Result<Command> {
        let mut out = Vec::new();
        while !self.eat(")") {
            let mut c = self.command()?;
            loop {
                let and = self.eat_word("and");
                if !and && !self.eat_word("or") {
                    break;
                }
                let word = if and { "and" } else { "or" };
                let mut parts = vec![c, self.command()?];
                while self.eat_word(word) {
                    parts.push(self.command()?);
                }
                c = if and { Command::And(parts) } else { Command::Or(parts) };
            }
            out.push(c);
        }
        Ok(if out.len() == 1 { out.remove(0) } else { Command::Seq(out) })
    }

    fn boxed(&mut self) -> Result<Box<Command>> {
        self.command().map(Box::new)
    }

    fn text(&mut self) -> Result<Str> {
        match self.next()? {
            Token::Literal(s) => Ok(Str::Literal(s)),
            Token::Word(w) => self.name(&w, Kind::String).map(Str::Var),
            t => Err(format!("string expected, not {t:?}")),
        }
    }

    fn command(&mut self) -> Result<Command> {
        use Command as C;
        let word = match self.next()? {
            Token::Literal(s) => return Ok(C::Match(Str::Literal(s))),
            Token::Symbol(s) => {
                return match s {
                    "(" => self.list(),
                    "[" => Ok(C::LeftSlice),
                    "]" => Ok(C::RightSlice),
                    "<-" => self.text().map(C::SliceFrom),
                    "->" => self.named(Kind::String).map(C::SliceTo),
                    "=>" => self.named(Kind::String).map(C::AssignTo),
                    "<+" => self.text().map(|s| C::Insert(s, true)),
                    "$" => self.integer_command(),
                    _ => Err(format!("unexpected {s}")),
                };
            }
            Token::Number(n) => return Err(format!("unexpected {n}")),
            Token::Word(w) => w,
        };
        if !self.is_keyword(&word) {
            return match self.names.get(&word) {
                Some((Kind::Routine, i)) => Ok(C::Call(*i)),
                Some((Kind::Boolean, i)) => Ok(C::Bool(*i)),
                Some((Kind::Grouping, i)) => Ok(C::Grouping(*i, false)),
                Some((Kind::String, i)) => Ok(C::Match(Str::Var(*i))),
                _ => Err(format!("unexpected {word}")),
            };
        }
        Ok(match word.as_str() {
            "not" => C::Not(self.boxed()?),
            "try" => C::Try(self.boxed()?),
            "test" => C::Test(self.boxed()?),
            "do" => C::Do(self.boxed()?),
            "fail" => C::Fail(self.boxed()?),
            "goto" => C::Goto(self.boxed()?),
            "gopast" => C::GoPast(self.boxed()?),
            "repeat" => C::Repeat(self.boxed()?),
            "backwards" => C::Backwards(self.boxed()?),
            "loop" => C::Loop(self.integer(0)?, self.boxed()?),
            "atleast" => C::AtLeast(self.integer(0)?, self.boxed()?),
            "setlimit" => {
                let to = self.boxed()?;
                if !self.eat_word("for") {
                    return Err("for expected".to_owned());
                }
                C::SetLimit(to, self.boxed()?)
            }
            "hop" => C::Hop(self.integer(0)?),
            "next" => C::Next,
            "tomark" => C::ToMark(self.integer(0)?),
            "atmark" => C::AtMark(self.integer(0)?),
            "setmark" => C::SetMark(self.named(Kind::Integer)?),
            "tolimit" => C::ToLimit,
            "atlimit" => C::AtLimit,
            "delete" => C::Delete,
            "insert" => C::Insert(self.text()?, true),
            "attach" => C::Insert(self.text()?, false),
            "set" => C::SetBool(self.named(Kind::Boolean)?, true),
            "unset" => C::SetBool(self.named(Kind::Boolean)?, false),
            "non" => {
                self.eat("-");
                C::Grouping(self.named(Kind::Grouping)?, true)
            }
            "true" => C::Signal(true),
            "false" => C::Signal(false),
            "substring" => {
                self.program.among_tables.push(Among::default());
                let among = self.program.among_tables.len() - 1;
                if self.substring.replace(among).is_some() {
                    return Err("substring without among".to_owned());
                }
                C::Substring(among)
            }
            "among" => self.among()?,
            _ => return Err(format!("{word} is not supported")),
        })
    }

    fn among(&mut self) -> Result<Command> {
        // Without a `substring` before it, it looks for its strings itself.
        let before = self.substring.take();
        let index = before.unwrap_or_else(|| {
            self.program.among_tables.push(Among::default());
            self.program.among_tables.len() - 1
        });
        let mut among = Among::default();
        let mut waiting: Vec<(Vec<u8>, Option<usize>)> = Vec::new();
        self.expect("(")?;
        while !self.eat(")") {
            if self.eat("(") {
                let commands = self.list()?;
                if waiting.is_empty() && among.cases.is_empty() {
                    among.starter = Some(commands);
                    continue;
                }
                among.actions.push(commands);
                let action = Some(among.actions.len() - 1);
                among.cases.extend(waiting.drain(..).map(|(s, condition)| (s, Case { action, condition })));
                continue;
            }
            let Token::Literal(s) = self.next()? else { return Err("string expected in among".to_owned()) };
            let names = &self.names;
            let condition = match self.tokens.peek() {
                Some(Token::Word(w)) => names.get(w).filter(|(k, _)| *k == Kind::Routine).map(|(_, i)| *i),
                _ => None,
            };
            if condition.is_some() {
                self.next()?;
            }
            waiting.push((s, condition));
        }
        among.cases.extend(waiting.into_iter().map(|(s, condition)| (s, Case { action: None, condition })));
        let lengths: BTreeSet<usize> = among.cases.keys().map(Vec::len).collect();
        among.lengths = lengths.into_iter().rev().collect();
        self.program.among_tables[index] = among;
        let run = Command::Among(index);
        Ok(if before.is_some() { run } else { Command::Seq(vec![Command::Substring(index), run]) })
    }

    /// What follows a `$`: a comparison, or a change of a variable.
    fn integer_command(&mut self) -> Result<Command> {
        if self.eat("(") {
            let left = self.integer(0)?;
            let relation = self.relation()?.ok_or("comparison expected")?;
            let right = self.integer(0)?;
            self.expect(")")?;
            return Ok(Command::Compare(left, relation, right));
        }
        let var = self.named(Kind::Integer)?;
        if let Some(relation) = self.relation()? {
            return Ok(Command::Compare(Int::Var(var), relation, self.integer(0)?));
        }
        let op = match self.next()? {
            Token::Symbol("=") => '=',
            Token::Symbol("+=") => '+',
            Token::Symbol("-=") => '-',
            Token::Symbol("*=") => '*',
            Token::Symbol("/=") => '/',
            t => return Err(format!("unexpected {t:?}")),
        };
        Ok(Command::Set(var, op, self.integer(0)?))
    }

    fn relation(&mut self) -> Result<Option<Relation>> {
        let all = [
            ("==", Relation::Eq),
            ("!=", Relation::Ne),
            ("<=", Relation::Le),
            (">=", Relation::Ge),
            ("<", Relation::Lt),
            (">", Relation::Gt),
        ];
        Ok(all.into_iter().find(|(s, _)| self.eat(s)).map(|(_, r)| r))
    }

    /// An expression of operators that bind more than `above`.
    fn integer(&mut self, above: u8) -> Result<Int> {
        let mut left = match self.next()? {
            Token::Number(n) => Int::Const(n),
            Token::Symbol("-") => Int::Neg(Box::new(self.integer(100)?)),
            Token::Symbol("(") => {
                let inner = self.integer(0)?;
                self.expect(")")?;
                inner
            }
            Token::Word(w) if self.is_keyword(&w) => match w.as_str() {
                "maxint" => Int::Const(i64::from(i32::MAX)),
                "minint" => Int::Const(i64::from(i32::MIN)),
                "cursor" => Int::Cursor,
                "limit" => Int::Limit,
                "len" => Int::Len,
                "size" => Int::Size,
                "lenof" | "sizeof" => {
                    let chars = w == "lenof";
                    let count = |s: Vec<u8>| if chars { String::from_utf8_lossy(&s).chars().count() } else { s.len() };
                    match self.text()? {
                        Str::Literal(s) => Int::Const(i64::try_from(count(s)).map_err(|e| e.to_string())?),
                        Str::Var(v) if chars => Int::LenOf(v),
                        Str::Var(v) => Int::SizeOf(v),
                    }
                }
                _ => return Err(format!("unexpected {w}")),
            },
            Token::Word(w) => Int::Var(self.name(&w, Kind::Integer)?),
            t => return Err(format!("integer expected, not {t:?}")),
        };
        loop {
            let (op, binding) = match self.tokens.peek() {
                Some(Token::Symbol("+")) => ('+', 1),
                Some(Token::Symbol("-")) => ('-', 1),
                Some(Token::Symbol("*")) => ('*', 2),
                Some(Token::Symbol("/")) => ('/', 2),
                _ => return Ok(left),
            };
            if binding <= above {
                return Ok(left);
            }
            self.next()?;
            left = Int::Math(Box::new(left), op, Box::new(self.integer(binding)?));
        }
    }
}
