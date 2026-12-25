//! `tsquery`: a boolean expression over lexemes (`tsquery.c`, `tsquery_cleanup.c`,
//! `tsquery_op.c`).

use crate::tsvector::{MAX_BYTES, MAX_LEXEME, MAX_POSITION, Reader, Token, TokenMode, Tokens, is_operator, is_space, write_quoted};
use crate::{SqlError, SqlResult, code, stack};
use std::cmp::Ordering;
use std::fmt::Write as _;

/// The operators, with the numbers they have in Postgres.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Op {
    Not = 1,
    And = 2,
    Or = 3,
    Phrase = 4,
}

impl Op {
    fn priority(self) -> u8 {
        match self {
            Op::Or => 1,
            Op::And => 2,
            Op::Phrase => 3,
            Op::Not => 4,
        }
    }
}

/// A lexeme to look for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Operand {
    pub word: String,
    /// The weights it may have, a bit for each (`D` is the lowest); 0 for any.
    pub weights: u8,
    /// Match every lexeme that starts with it.
    pub prefix: bool,
}

/// A node of a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Operand(Operand),
    /// Where a stop word was; only while a query is built.
    Stop,
    Operator {
        op: Op,
        /// How far apart the operands of [`Op::Phrase`] are.
        distance: u16,
        /// How far ahead the left operand is. The right one (the only one of [`Op::Not`]) is next.
        left: usize,
    },
}

/// A query in prefix notation, as Postgres stores it: each operator, its right operand, then its
/// left one. Flat, so that a deep one is dropped and cloned without recursion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TsQuery(pub Vec<Item>);

/// How the text of a query is read (the `P_TSQ_*` flags).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// Operators and parentheses (`to_tsquery`).
    Standard,
    /// All of it is one operand (`plainto_tsquery`).
    Plain,
    /// Quotes, `or` and `-` (`websearch_to_tsquery`).
    Web,
}

/// Collects the items of a query, operands before their operators.
pub struct Builder<'a> {
    input: &'a str,
    items: Vec<Item>,
    bytes: usize,
}

impl Builder<'_> {
    /// `pushValue`.
    pub fn operand(&mut self, word: &str, weights: u8, prefix: bool) -> SqlResult<()> {
        let limit = |what: &str| SqlError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("{what} in tsquery: \"{}\"", self.input));
        if word.len() > MAX_LEXEME {
            return Err(limit("word is too long"));
        }
        if self.bytes > MAX_BYTES {
            return Err(limit("value is too big"));
        }
        self.bytes += word.len() + 1;
        self.items.push(Item::Operand(Operand { word: word.to_owned(), weights, prefix }));
        Ok(())
    }

    /// `pushStop`.
    pub fn stop(&mut self) {
        self.items.push(Item::Stop);
    }

    /// `pushOperator`.
    pub fn operator(&mut self, op: Op, distance: u16) {
        self.items.push(Item::Operator { op, distance: if op == Op::Phrase { distance } else { 0 }, left: 0 });
    }
}

/// Turns the text of an operand (with its weights and prefix flag) into items.
pub type PushOperand<'a> = dyn FnMut(&mut Builder, &str, u8, bool) -> SqlResult<()> + 'a;

enum Lexed {
    Operand { word: String, weights: u8, prefix: bool },
    Operator(Op, u16),
    Open,
    Close,
    End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    FirstOperand,
    Operand,
    Operator,
}

struct Parser<'a> {
    input: &'a str,
    chars: &'a [char],
    at: usize,
    depth: i64,
    expect: Expect,
    syntax: Syntax,
}

impl Parser<'_> {
    fn syntax_error(&self) -> SqlError {
        SqlError::syntax(format!("syntax error in tsquery: \"{}\"", self.input))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    /// An operand, or `None` at the end of the input.
    fn word(&mut self) -> SqlResult<Option<String>> {
        let mode = if self.syntax == Syntax::Web { TokenMode::WebQuery } else { TokenMode::Query };
        let mut tokens = Tokens { input: self.input, chars: self.chars, at: self.at, mode };
        let token = tokens.next()?;
        if token.is_some() {
            self.at = tokens.at;
        }
        Ok(token.map(|Token { word, .. }| word))
    }

    /// The weights and the prefix flag after an operand (`:AB*`).
    fn modifiers(&mut self) -> (u8, bool) {
        let (mut weights, mut prefix) = (0, false);
        if self.peek() != Some(':') {
            return (weights, prefix);
        }
        self.at += 1;
        while let Some(c) = self.peek() {
            match crate::tsvector::weight_of(c) {
                Some(w) => weights |= 1 << w,
                None if c == '*' => prefix = true,
                None => break,
            }
            self.at += 1;
        }
        (weights, prefix)
    }

    /// `<->` or `<N>`; `None` (and nothing read) if there is none.
    fn phrase_operator(&mut self) -> SqlResult<Option<u16>> {
        let rest = &self.chars[self.at..];
        if rest.first() != Some(&'<') {
            return Ok(None);
        }
        let digits: String = rest[1..].iter().take_while(|c| c.is_ascii_digit()).collect();
        let (distance, end) = match rest.get(1) {
            Some('-') => (1, 2),
            _ if digits.is_empty() => return Ok(None),
            _ => {
                let distance = digits.parse().ok().filter(|d| *d <= MAX_POSITION).ok_or_else(distance_error)?;
                (distance, 1 + digits.len())
            }
        };
        // Postgres reads the operator only when something follows it.
        if rest.get(end) != Some(&'>') || rest.len() == end + 1 {
            return Ok(None);
        }
        self.at += end + 1;
        Ok(Some(distance))
    }

    /// Whether `or` here is an operator of a web query: a word of its own that something follows.
    fn is_or(&self) -> bool {
        let rest = &self.chars[self.at..];
        let [o, r, next, after @ ..] = rest else { return false };
        o.eq_ignore_ascii_case(&'o')
            && r.eq_ignore_ascii_case(&'r')
            && !(matches!(next, '-' | '_') || next.is_alphanumeric())
            && after.iter().any(|c| !is_space(*c))
    }

    fn next(&mut self) -> SqlResult<Lexed> {
        match self.syntax {
            Syntax::Standard => self.next_standard(),
            Syntax::Web => self.next_web(),
            Syntax::Plain if self.at == 0 && !self.input.is_empty() => {
                self.at = self.chars.len();
                Ok(Lexed::Operand { word: self.input.to_owned(), weights: 0, prefix: false })
            }
            Syntax::Plain => Ok(Lexed::End),
        }
    }

    fn operator(&mut self, op: Op, distance: u16) -> Lexed {
        self.expect = Expect::Operand;
        Lexed::Operator(op, distance)
    }

    fn next_standard(&mut self) -> SqlResult<Lexed> {
        loop {
            let c = self.peek();
            if c.is_some_and(is_space) {
                self.at += 1;
                continue;
            }
            if self.expect != Expect::Operator {
                match c {
                    Some('!') => {
                        self.at += 1;
                        return Ok(self.operator(Op::Not, 0));
                    }
                    Some('(') => {
                        self.at += 1;
                        self.expect = Expect::Operand;
                        self.depth += 1;
                        return Ok(Lexed::Open);
                    }
                    Some(':') => return Err(self.syntax_error()),
                    _ => {}
                }
                return match self.word()? {
                    Some(word) => {
                        let (weights, prefix) = self.modifiers();
                        self.expect = Expect::Operator;
                        Ok(Lexed::Operand { word, weights, prefix })
                    }
                    None if self.expect == Expect::FirstOperand => Ok(Lexed::End),
                    None => Err(SqlError::syntax(format!("no operand in tsquery: \"{}\"", self.input))),
                };
            }
            if let Some(distance) = self.phrase_operator()? {
                return Ok(self.operator(Op::Phrase, distance));
            }
            self.at += 1;
            return match c {
                Some('&') => Ok(self.operator(Op::And, 0)),
                Some('|') => Ok(self.operator(Op::Or, 0)),
                Some(')') if self.depth > 0 => {
                    self.depth -= 1;
                    Ok(Lexed::Close)
                }
                None if self.depth == 0 => Ok(Lexed::End),
                _ => Err(self.syntax_error()),
            };
        }
    }

    fn next_web(&mut self) -> SqlResult<Lexed> {
        loop {
            let c = self.peek();
            if c.is_some_and(is_space) {
                self.at += 1;
                continue;
            }
            if self.expect == Expect::Operator {
                return Ok(match c {
                    None => Lexed::End,
                    Some(_) if self.is_or() => {
                        self.at += 2;
                        self.operator(Op::Or, 0)
                    }
                    Some(c) if is_operator(c) => {
                        self.at += 1;
                        continue;
                    }
                    Some(_) => self.operator(Op::And, 0),
                });
            }
            match c {
                Some('-') => {
                    self.at += 1;
                    return Ok(self.operator(Op::Not, 0));
                }
                Some('"') => {
                    let word: String = self.chars[self.at + 1..].iter().take_while(|c| **c != '"').collect();
                    self.at = (self.at + 2 + word.chars().count()).min(self.chars.len());
                    self.expect = Expect::Operator;
                    return Ok(Lexed::Operand { word, weights: 0, prefix: false });
                }
                Some(c) if is_operator(c) => {
                    self.at += 1;
                    self.expect = Expect::Operand;
                    continue;
                }
                _ => {}
            }
            return Ok(match self.word()? {
                Some(word) => {
                    self.expect = Expect::Operator;
                    Lexed::Operand { word, weights: 0, prefix: false }
                }
                None => Lexed::End,
            });
        }
    }

    /// Operands and operators to prefix notation, backwards (`makepol`).
    fn expression(&mut self, out: &mut Builder, push: &mut PushOperand) -> SqlResult<()> {
        stack::check()?;
        let mut waiting: Vec<(Op, u16)> = Vec::new();
        loop {
            match self.next()? {
                Lexed::Operand { word, weights, prefix } => push(out, &word, weights, prefix)?,
                Lexed::Operator(op, distance) => {
                    // NOT is right associative, unlike the others.
                    let keep = |w: Op| if op == Op::Not { op.priority() >= w.priority() } else { op.priority() > w.priority() };
                    while let Some((w, d)) = waiting.pop_if(|(w, _)| !keep(*w)) {
                        out.operator(w, d);
                    }
                    if waiting.len() == 32 {
                        return Err(SqlError::new(code::PROGRAM_LIMIT_EXCEEDED, "tsquery is too complex"));
                    }
                    waiting.push((op, distance));
                }
                Lexed::Open => self.expression(out, push)?,
                Lexed::Close => break,
                Lexed::End => {
                    // A web query that ends with an operator: its operand is missing.
                    if self.syntax == Syntax::Web && self.expect == Expect::Operand {
                        out.stop();
                    }
                    break;
                }
            }
        }
        for (op, distance) in waiting.into_iter().rev() {
            out.operator(op, distance);
        }
        Ok(())
    }
}

/// The error for the distance of a phrase operator.
pub fn distance_error() -> SqlError {
    SqlError::new(
        code::INVALID_PARAMETER_VALUE,
        format!("distance in phrase operator must be an integer value between zero and {MAX_POSITION} inclusive"),
    )
}

/// A query, and the NOTICE Postgres sends when nothing (or nothing but stop words) is in it.
pub struct Parsed {
    pub query: TsQuery,
    pub notice: Option<String>,
}

/// `parse_tsquery`.
pub fn parse(s: &str, syntax: Syntax, push: &mut PushOperand) -> SqlResult<Parsed> {
    let chars: Vec<char> = s.chars().collect();
    let mut parser = Parser { input: s, chars: &chars, at: 0, depth: 0, expect: Expect::FirstOperand, syntax };
    let mut out = Builder { input: s, items: Vec::new(), bytes: 0 };
    parser.expression(&mut out, push)?;
    let mut items = out.items;
    if items.is_empty() {
        let notice = Some(format!("text-search query doesn't contain lexemes: \"{s}\""));
        return Ok(Parsed { query: TsQuery::default(), notice });
    }
    items.reverse();
    link(&mut items)?;
    let query = TsQuery(items);
    // `TSQUERY_TOO_BIG`: against MaxAllocSize, with 12 bytes an item.
    if 8 + 12 * query.0.len() + query.text_size() > 0x3fff_ffff {
        return Err(SqlError::new(code::PROGRAM_LIMIT_EXCEEDED, "tsquery is too large"));
    }
    if !query.0.contains(&Item::Stop) {
        return Ok(Parsed { query, notice: None });
    }
    let query = query.without_stops()?;
    let notice = query.0.is_empty().then(|| "text-search query contains only stop words or doesn't contain lexemes, ignored".to_owned());
    Ok(Parsed { query, notice })
}

/// Finds the left operand of each operator (`findoprnd`).
fn link(items: &mut [Item]) -> SqlResult<()> {
    // Where the operands already passed start, the nearest last.
    let mut starts: Vec<usize> = Vec::new();
    for i in (0..items.len()).rev() {
        if let Item::Operator { op, left, .. } = &mut items[i] {
            let missing = || SqlError::internal("malformed tsquery: operand not found");
            starts.pop().ok_or_else(missing)?;
            *left = if *op == Op::Not { 1 } else { starts.pop().ok_or_else(missing)? - i };
        }
        starts.push(i);
    }
    if starts.len() > 1 { Err(SqlError::internal("malformed tsquery: extra nodes")) } else { Ok(()) }
}

/// A subtree without its stop words, and how much wider the phrase operators to the left and to
/// the right of it get (`clean_stopword_intree`).
struct Cleaned {
    items: Option<Vec<Item>>,
    left: u16,
    right: u16,
}

/// The CRC Postgres compares operands by (`COMP_LEGACY_CRC32`).
fn legacy_crc(word: &str) -> i32 {
    let crc = word.bytes().fold(u32::MAX, |crc, b| {
        let index = (crc >> 24) ^ u32::from(b);
        let entry = (0..8).fold(index, |c, _| if c & 1 == 1 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 });
        entry ^ (crc << 8)
    });
    (!crc).cast_signed()
}

impl TsQuery {
    /// `tsqueryin`.
    pub fn parse(s: &str) -> SqlResult<TsQuery> {
        parse(s, Syntax::Standard, &mut |out, word, weights, prefix| out.operand(word, weights, prefix)).map(|p| p.query)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn operands(&self) -> impl Iterator<Item = &Operand> {
        self.0.iter().filter_map(|i| if let Item::Operand(o) = i { Some(o) } else { None })
    }

    /// The query with any weight and no prefix match: what [`TsQuery::total_cmp`] compares.
    #[must_use]
    pub fn without_modifiers(&self) -> TsQuery {
        let mut query = self.clone();
        for item in &mut query.0 {
            if let Item::Operand(o) = item {
                (o.weights, o.prefix) = (0, false);
            }
        }
        query
    }

    /// The bytes of the operands, each with its NUL.
    fn text_size(&self) -> usize {
        self.operands().map(|o| o.word.len() + 1).sum()
    }

    /// Two queries joined by an operator; an empty one leaves the other alone.
    #[must_use]
    pub fn join(self, op: Op, distance: u16, right: TsQuery) -> TsQuery {
        if self.is_empty() {
            return right;
        }
        if right.is_empty() {
            return self;
        }
        TsQuery(joined(op, distance, right.0, self.0))
    }

    /// `!!`.
    #[must_use]
    pub fn negated(mut self) -> TsQuery {
        if !self.is_empty() {
            self.0.insert(0, Item::Operator { op: Op::Not, distance: 0, left: 1 });
        }
        self
    }

    fn without_stops(&self) -> SqlResult<TsQuery> {
        Ok(TsQuery(self.clean(0)?.items.unwrap_or_default()))
    }

    fn clean(&self, at: usize) -> SqlResult<Cleaned> {
        stack::check()?;
        let (op, distance, left_at) = match &self.0[at] {
            Item::Stop => return Ok(Cleaned { items: None, left: 0, right: 0 }),
            item @ Item::Operand(_) => return Ok(Cleaned { items: Some(vec![item.clone()]), left: 0, right: 0 }),
            Item::Operator { op, distance, left } => (*op, *distance, at + left),
        };
        if op == Op::Not {
            let inner = self.clean(at + 1)?;
            return Ok(Cleaned { items: inner.items.map(|i| TsQuery(i).negated().0), ..inner });
        }
        let (l, r) = (self.clean(left_at)?, self.clean(at + 1)?);
        let phrase = op == Op::Phrase;
        // Distances are 16 bits wide in Postgres, and wrap.
        let sum = |parts: [u16; 3]| parts.into_iter().fold(0u16, u16::wrapping_add);
        Ok(match (l.items, r.items) {
            (None, None) => {
                let both = if phrase { sum([l.left, distance, r.left]) } else { l.left.max(r.left) };
                Cleaned { items: None, left: both, right: both }
            }
            (None, items) => Cleaned { items, left: if phrase { sum([l.left, distance, r.left]) } else { r.left }, right: r.right },
            (items, None) => Cleaned { items, left: l.left, right: if phrase { sum([l.right, distance, r.right]) } else { l.right } },
            (Some(li), Some(ri)) if phrase => {
                let distance = sum([distance, l.right, r.left]);
                Cleaned { items: Some(joined(op, distance, ri, li)), left: l.left, right: r.right }
            }
            (Some(li), Some(ri)) => Cleaned { items: Some(joined(op, 0, ri, li)), left: 0, right: 0 },
        })
    }

    /// The part of the query an index can look up, without its negations; `None` if that is
    /// everything (`clean_NOT`).
    fn without_negations(&self, at: usize) -> SqlResult<Option<Vec<Item>>> {
        stack::check()?;
        let Item::Operator { op, distance, left } = &self.0[at] else { return Ok(Some(vec![self.0[at].clone()])) };
        if *op == Op::Not {
            return Ok(None);
        }
        let l = self.without_negations(at + left)?;
        if *op == Op::Or && l.is_none() {
            return Ok(None);
        }
        let r = self.without_negations(at + 1)?;
        Ok(match (l, r) {
            (Some(l), Some(r)) => Some(joined(*op, *distance, r, l)),
            _ if *op == Op::Or => None,
            (l, r) => l.or(r),
        })
    }

    /// `querytree`.
    pub fn index_part(&self) -> SqlResult<String> {
        if self.is_empty() {
            return Ok(String::new());
        }
        self.without_negations(0)?.map_or_else(|| Ok("T".to_owned()), |items| TsQuery(items).text())
    }

    /// `tsqueryout`.
    pub fn text(&self) -> SqlResult<String> {
        if self.is_empty() { Ok(String::new()) } else { self.infix(0, 0, false) }
    }

    fn infix(&self, at: usize, parent: u8, right_of_phrase: bool) -> SqlResult<String> {
        stack::check()?;
        let mut out = String::new();
        let (op, distance, left) = match &self.0[at] {
            Item::Stop => return Ok(out),
            Item::Operand(o) => {
                let _ = write_quoted(&mut out, &o.word);
                if o.weights != 0 || o.prefix {
                    out.push(':');
                    out.push_str(if o.prefix { "*" } else { "" });
                    out.extend(
                        [(3, 'A'), (2, 'B'), (1, 'C'), (0, 'D')].iter().filter(|(bit, _)| o.weights >> bit & 1 == 1).map(|(_, c)| c),
                    );
                }
                return Ok(out);
            }
            Item::Operator { op, distance, left } => (*op, *distance, at + left),
        };
        let priority = op.priority();
        if op == Op::Not {
            let _ = write!(out, "!{}", self.infix(at + 1, priority, false)?);
        } else {
            out = self.infix(left, priority, false)?;
            let right = self.infix(at + 1, priority, op == Op::Phrase)?;
            let _ = match op {
                Op::Or => write!(out, " | {right}"),
                Op::Phrase if distance == 1 => write!(out, " <-> {right}"),
                Op::Phrase => write!(out, " <{}> {right}", distance.cast_signed()),
                _ => write!(out, " & {right}"),
            };
        }
        if priority < parent || (op == Op::Phrase && right_of_phrase) {
            out = format!("( {out} )");
        }
        Ok(out)
    }

    /// The btree order (`CompareTSQ`).
    pub fn total_cmp(&self, other: &TsQuery) -> Ordering {
        let by_size = self.0.len().cmp(&other.0.len()).then_with(|| self.text_size().cmp(&other.text_size()));
        if by_size.is_ne() || self.is_empty() {
            return by_size;
        }
        // Pairs of subtrees still to compare, and the distances of phrase operators, which count
        // once their operands are equal.
        enum Todo {
            Nodes(usize, usize),
            Distance(u16, u16),
        }
        let mut todo = vec![Todo::Nodes(0, 0)];
        while let Some(next) = todo.pop() {
            let order = match next {
                Todo::Distance(a, b) => b.cmp(&a),
                Todo::Nodes(i, j) => match (&self.0[i], &other.0[j]) {
                    (Item::Operand(a), Item::Operand(b)) => {
                        legacy_crc(&b.word).cmp(&legacy_crc(&a.word)).then_with(|| a.word.as_bytes().cmp(b.word.as_bytes()))
                    }
                    (Item::Operator { op: a, distance: da, left: la }, Item::Operator { op: b, distance: db, left: lb }) => {
                        todo.push(Todo::Distance(*da, *db));
                        if *a != Op::Not && a == b {
                            todo.push(Todo::Nodes(i + la, j + lb));
                        }
                        todo.push(Todo::Nodes(i + 1, j + 1));
                        b.cmp(a)
                    }
                    (Item::Operator { .. }, _) => Ordering::Less,
                    (_, Item::Operator { .. }) => Ordering::Greater,
                    _ => Ordering::Equal,
                },
            };
            if order.is_ne() {
                return order;
            }
        }
        Ordering::Equal
    }

    /// `tsquerysend`.
    pub fn to_binary(&self) -> Vec<u8> {
        let mut out = u32::try_from(self.0.len()).unwrap_or(u32::MAX).to_be_bytes().to_vec();
        for item in &self.0 {
            match item {
                Item::Operand(o) => {
                    out.extend([1, o.weights, u8::from(o.prefix)]);
                    out.extend_from_slice(o.word.as_bytes());
                    out.push(0);
                }
                Item::Operator { op, distance, .. } => {
                    out.extend([2, *op as u8]);
                    if *op == Op::Phrase {
                        out.extend_from_slice(&distance.to_be_bytes());
                    }
                }
                Item::Stop => {}
            }
        }
        out
    }

    /// `tsqueryrecv`.
    pub fn from_binary(bytes: &[u8]) -> SqlResult<TsQuery> {
        let mut r = Reader(bytes);
        let count = r.u32()?;
        // `MaxAllocSize / sizeof(QueryItem)`.
        if count > 0x3fff_ffff / 12 {
            return Err(SqlError::internal("invalid size of tsquery"));
        }
        let mut items = Vec::new();
        let mut text = 0;
        for i in 0..count {
            items.push(match r.u8()? {
                1 => {
                    let (weights, prefix, word) = (r.u8()?, r.u8()? != 0, r.string()?);
                    if weights > 0xF {
                        return Err(SqlError::internal("invalid tsquery: invalid weight bitmap"));
                    }
                    if word.is_empty() {
                        return Err(SqlError::internal("invalid tsquery: empty operand"));
                    }
                    if word.len() > MAX_LEXEME {
                        return Err(SqlError::internal("invalid tsquery: operand too long"));
                    }
                    if text > MAX_BYTES {
                        return Err(SqlError::internal("invalid tsquery: total operand length exceeded"));
                    }
                    text += word.len() + 1;
                    Item::Operand(Operand { word, weights, prefix })
                }
                2 => {
                    let op = match r.u8()? {
                        1 => Op::Not,
                        2 => Op::And,
                        3 => Op::Or,
                        4 => Op::Phrase,
                        n => {
                            return Err(SqlError::internal(format!("invalid tsquery: unrecognized operator type {}", n.cast_signed())));
                        }
                    };
                    if i == count - 1 {
                        return Err(SqlError::internal("invalid pointer to right operand"));
                    }
                    let distance = if op == Op::Phrase { r.u16()? } else { 0 };
                    if distance > MAX_POSITION {
                        return Err(SqlError::internal(format!("invalid tsquery: invalid phrase distance {distance}")));
                    }
                    Item::Operator { op, distance, left: 0 }
                }
                n => return Err(SqlError::internal(format!("unrecognized tsquery node type: {}", n.cast_signed()))),
            });
        }
        r.end()?;
        link(&mut items)?;
        Ok(TsQuery(items))
    }
}

/// An operator over two subtrees.
fn joined(op: Op, distance: u16, right: Vec<Item>, left: Vec<Item>) -> Vec<Item> {
    let mut items = Vec::with_capacity(1 + right.len() + left.len());
    items.push(Item::Operator { op, distance, left: 1 + right.len() });
    items.extend(right);
    items.extend(left);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(s: &str) -> String {
        TsQuery::parse(s).and_then(|q| q.text()).unwrap_or_else(|e| e.message.to_string())
    }

    // The outputs are PostgreSQL 18's.
    #[test]
    fn input_and_output() {
        for (input, output) in [
            ("a&b|c", "'a' & 'b' | 'c'"),
            ("a&(b|c)", "'a' & ( 'b' | 'c' )"),
            ("!(a|b)", "!( 'a' | 'b' )"),
            ("!!a", "!!'a'"),
            ("a <-> b <2> c", "'a' <-> 'b' <2> 'c'"),
            ("a <-> (b <-> c)", "'a' <-> ( 'b' <-> 'c' )"),
            ("a:*b & c:DA", "'a':*B & 'c':AD"),
            ("", ""),
            ("a b", "syntax error in tsquery: \"a b\""),
            ("a &", "no operand in tsquery: \"a &\""),
            ("(a", "syntax error in tsquery: \"(a\""),
            ("a)", "syntax error in tsquery: \"a)\""),
            ("a <16385> b", "distance in phrase operator must be an integer value between zero and 16384 inclusive"),
        ] {
            assert_eq!(round(input), output, "{input}");
        }
    }

    #[test]
    fn binary_round_trip() {
        let q = TsQuery::parse("a:*A <3> (b | !c) & d").expect("parse");
        let b = q.to_binary();
        assert_eq!(TsQuery::from_binary(&b).expect("decode"), q);
        for n in 0..b.len() {
            assert!(TsQuery::from_binary(&b[..n]).is_err(), "{n}");
        }
    }

    #[test]
    fn deep_queries_do_not_overflow_the_stack() {
        let deep = format!("{}a", "!".repeat(20));
        assert_eq!(round(&deep), format!("{}'a'", "!".repeat(20)));
        let nested = format!("{}a{}", "(".repeat(1_000_000), ")".repeat(1_000_000));
        assert_eq!(round(&nested), "stack depth limit exceeded");
        let long = vec!["a"; 100_000].join("&");
        assert_eq!(TsQuery::parse(&long).map(|q| q.0.len()).ok(), Some(199_999));
    }
}
