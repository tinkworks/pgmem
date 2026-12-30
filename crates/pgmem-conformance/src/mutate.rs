//! Seeded mutation of SQL text and of protocol v3 byte streams, for [`crate::fuzz`].

use crate::generate::Rng;

/// No input is longer: a run of large ones tests the machine, not pgmem.
const MAX_BYTES: usize = 64 << 10;

/// How often a nested or chained piece repeats. The largest is past the parser's recursion limit (about 2,200).
const REPEATS: &[usize] = &[1, 2, 3, 10, 40, 200, 1000, 2500];

/// What a piece of a statement nests in.
const SQL_NESTS: &[(&str, &str)] = &[
    ("(", ")"),
    ("abs(", ")"),
    ("row(", ")"),
    ("array[", "]"),
    ("not ", ""),
    ("- ", ""),
    ("(select ", ")"),
    ("case when true then ", " end"),
    ("coalesce(null, ", ")"),
    ("exists (select ", ")"),
];

/// What a piece of a string literal nests in: jsonpath, json, arrays, records, regexes, tsquery.
const TEXT_NESTS: &[(&str, &str)] =
    &[("(", ")"), ("[", "]"), ("{", "}"), ("{\"a\":", "}"), ("!(", ")"), ("-", ""), ("$.a ? (@ == ", ")"), ("\"", "\"")];

const CHAINS: &[&str] = &["+", "||", " and ", " or ", " union all select ", "::text::", ", ", " = ", "->", " join t on true join ", "; "];

const TOKENS: &[&str] = &[
    "null",
    "0",
    "-1",
    "''",
    "'{}'",
    "'[]'",
    "'infinity'",
    "'NaN'",
    "1e10",
    "0.1",
    "*",
    "(",
    ")",
    "[",
    "]",
    ",",
    ";",
    "$1",
    "::",
    "'",
    "\"",
    "$$",
    "/*",
    "--",
    "select",
    "from",
    "where",
    "group by",
    "order by",
    "limit",
    "with recursive",
    "lateral",
    "over ()",
    "distinct",
    "::int[]",
    "::jsonb",
    "::date",
    "::numeric",
    "::interval",
    "::tsquery",
    "is null",
    "between",
    "in",
    "as",
    "e'\\",
    "U&'\\",
];

/// Values at the ends of the integer types. Not for statements that run: `generate_series` or
/// `repeat` up to one takes PostgreSQL as much time or memory.
const LARGE: &[&str] = &["2147483647", "-2147483648", "9223372036854775807", "-9223372036854775808", "1e308", "99999999999999999999"];

const CHARS: &[char] =
    &['\0', '\'', '"', '\\', '$', '(', ')', '[', '{', '%', '\u{7f}', 'é', '\u{202e}', '😀', '\u{10ffff}', ' ', '\n', '0', 'x', ';'];

fn pick<'a, T>(rng: &mut Rng, of: &'a [T]) -> &'a T {
    &of[rng.below(of.len())]
}

/// Words, numbers, quoted strings, runs of blanks and single characters. Joined, they are `sql`.
fn split(sql: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        let mut token = String::from(c);
        if c == '\'' || c == '"' {
            for n in chars.by_ref() {
                token.push(n);
                if n == c {
                    break;
                }
            }
        } else if c.is_alphanumeric() || c == '_' {
            while let Some(n) = chars.next_if(|n| n.is_alphanumeric() || *n == '_') {
                token.push(n);
            }
        } else if c.is_whitespace() {
            while let Some(n) = chars.next_if(|n| n.is_whitespace()) {
                token.push(n);
            }
        }
        out.push(token);
    }
    out
}

/// A short range of `len` items, empty only when there are none.
fn range(rng: &mut Rng, len: usize) -> std::ops::Range<usize> {
    if len == 0 {
        return 0..0;
    }
    let at = rng.below(len);
    at..(at + 1 + rng.below(8)).min(len)
}

/// How often `piece` can repeat within what is left of [`MAX_BYTES`].
fn repeats(rng: &mut Rng, piece: usize) -> usize {
    (*pick(rng, REPEATS)).min(MAX_BYTES / 2 / piece.max(1)).max(1)
}

fn nest(rng: &mut Rng, nests: &[(&str, &str)], inner: &str) -> String {
    let (open, close) = *pick(rng, nests);
    let n = repeats(rng, open.len() + close.len());
    format!("{}{inner}{}", open.repeat(n), close.repeat(n))
}

fn mutate_chars(rng: &mut Rng, text: &str) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let r = range(rng, chars.len());
    match rng.below(4) {
        0 => drop(chars.drain(r)),
        1 => {
            let copy = chars[r.clone()].to_vec();
            chars.splice(r.start..r.start, copy);
        }
        2 => chars.insert(r.start, *pick(rng, CHARS)),
        _ => {
            let inner: String = chars[r.clone()].iter().collect();
            let nested = nest(rng, TEXT_NESTS, &inner);
            chars.splice(r, nested.chars());
        }
    }
    chars.into_iter().collect()
}

/// `sql` with one to four changes, which may take pieces of `other`. `large` allows numbers at
/// the ends of their types.
pub fn sql(rng: &mut Rng, sql: &str, other: &str, large: bool) -> String {
    let mut tokens = split(sql);
    for _ in 0..=rng.below(4) {
        let r = range(rng, tokens.len());
        match rng.below(9) {
            0 => drop(tokens.drain(r)),
            1 => {
                let copy = tokens[r.clone()].to_vec();
                tokens.splice(r.start..r.start, copy);
            }
            2 if !tokens.is_empty() => {
                let to = rng.below(tokens.len());
                tokens.swap(r.start, to);
            }
            3 => {
                let donor = split(other);
                let from = range(rng, donor.len());
                tokens.splice(r, donor[from].to_vec());
            }
            4 => {
                let nested = nest(rng, SQL_NESTS, &tokens[r.clone()].concat());
                tokens.splice(r, [nested]);
            }
            5 => {
                let link = tokens[r.clone()].concat();
                let op = *pick(rng, CHAINS);
                let n = repeats(rng, link.len() + op.len());
                tokens.splice(r, [vec![link; n + 1].join(op)]);
            }
            6 => {
                let from = if large && rng.chance(30) { LARGE } else { TOKENS };
                tokens.splice(r, [format!(" {} ", pick(rng, from))]);
            }
            7 => {
                let strings: Vec<usize> = (0..tokens.len()).filter(|i| tokens[*i].len() >= 2 && tokens[*i].starts_with('\'')).collect();
                if !strings.is_empty() {
                    let at = *pick(rng, &strings);
                    let inner = tokens[at].trim_matches('\'').to_owned();
                    tokens[at] = format!("'{}'", mutate_chars(rng, &inner));
                }
            }
            _ => tokens = split(&mutate_chars(rng, &tokens.concat())),
        }
        // Tokens may have grown by pieces of any size: keep a prefix.
        let mut left = MAX_BYTES;
        tokens.retain(|t| {
            let fits = t.len() <= left;
            left = if fits { left - t.len() } else { 0 };
            fits
        });
    }
    tokens.concat()
}

/// A frontend message.
pub fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend(i32::try_from(body.len() + 4).unwrap_or(i32::MAX).to_be_bytes());
    out.extend(body);
    out
}

pub fn startup() -> Vec<u8> {
    let body = b"\0\x03\0\0user\0pgmem\0database\0pgmem\0\0";
    let mut out = i32::try_from(body.len() + 4).unwrap_or(i32::MAX).to_be_bytes().to_vec();
    out.extend(body);
    out
}

fn cstr(s: &str) -> Vec<u8> {
    let mut out = s.as_bytes().to_vec();
    out.push(0);
    out
}

/// `sql` as a simple Query, then as Parse, Bind, Describe, Execute and Sync.
pub fn both_protocols(sql: &str) -> Vec<u8> {
    let mut out = startup();
    out.extend(message(b'Q', &cstr(sql)));
    out.extend(message(b'P', &[b"\0", cstr(sql).as_slice(), b"\0\0"].concat()));
    out.extend(message(b'B', b"\0\0\0\0\0\0\0\0"));
    out.extend(message(b'D', b"P\0"));
    out.extend(message(b'E', b"\0\0\0\0\0"));
    out.extend(message(b'S', b""));
    out
}

/// What [`stream`] prepares: every type with a binary format of its own, and COPY both ways.
const PREPARED: &[(&str, usize)] = &[
    ("select $1::int4, $2::text", 2),
    ("select $1::numeric, $2::float8", 2),
    ("select $1::jsonb, $2::jsonpath", 2),
    ("select $1::int4[], $2::text[]", 2),
    ("select $1::date, $2::timestamptz", 2),
    ("select $1::interval, $2::time", 2),
    ("select $1::uuid, $2::bytea", 2),
    ("select $1::int4range, $2::nummultirange", 2),
    ("select $1::inet, $2::macaddr", 2),
    ("select $1::bit(4), $2::varbit", 2),
    ("select $1::tsvector, $2::tsquery", 2),
    ("select $1::point, $2::polygon", 2),
    ("select $1::timetz, $2::bool", 2),
    ("select generate_series(1, 5)", 0),
    ("create temp table if not exists t (a int, b text)", 0),
    ("copy (select 1, 'x') to stdout (format binary)", 0),
    ("", 0),
];

const COPIES: &[&str] = &[
    "create temp table c (a int, b numeric, c text[]); copy c from stdin; select 1",
    "create temp table c (a int, b numeric, c text[]); copy c from stdin (format csv, header)",
    "create temp table c (a int, b numeric, c text[]); copy c from stdin (format binary)",
];

fn noise(rng: &mut Rng, max: usize) -> Vec<u8> {
    (0..rng.below(max + 1)).map(|_| if rng.chance(50) { 0 } else { u8::try_from(rng.below(256)).unwrap_or(0) }).collect()
}

/// A count or length: mostly `n`, sometimes one the message doesn't hold.
fn count(rng: &mut Rng, n: usize) -> i32 {
    match rng.below(20) {
        0 => -1,
        1 => i32::MAX,
        2 => i32::MIN,
        3 => 0x7fff,
        _ => i32::try_from(n).unwrap_or(0),
    }
}

fn short(rng: &mut Rng, n: usize) -> [u8; 2] {
    let [_, _, a, b] = count(rng, n).to_be_bytes();
    [a, b]
}

fn name(rng: &mut Rng) -> &'static [u8] {
    pick(rng, &[b"\0".as_slice(), b"\0", b"\0", b"s\0", b"none\0", b"\xff\0", b""])
}

fn extended(rng: &mut Rng, out: &mut Vec<u8>) {
    let (sql, params) = *pick(rng, PREPARED);
    let stmt = name(rng);
    let portal = name(rng);
    let mut body = [stmt, &cstr(sql), &short(rng, 0)].concat();
    if rng.chance(10) {
        body.extend(noise(rng, 12));
    }
    out.extend(message(b'P', &body));
    let mut body = [portal, stmt].concat();
    body.extend(short(rng, 1));
    let format = usize::from(rng.chance(80));
    body.extend(short(rng, format));
    body.extend(short(rng, params));
    for _ in 0..params {
        let value = noise(rng, 40);
        body.extend(count(rng, value.len()).to_be_bytes());
        body.extend(value);
    }
    body.extend(short(rng, 1));
    let format = usize::from(rng.chance(50));
    body.extend(short(rng, format));
    out.extend(message(b'B', &body));
    let kind = *pick(rng, b"SPPx");
    out.extend(message(b'D', &[&[kind], portal].concat()));
    let rows = rng.below(3);
    for _ in 0..=rng.below(2) {
        out.extend(message(b'E', &[portal, &count(rng, rows).to_be_bytes()].concat()));
    }
}

fn copy(rng: &mut Rng, out: &mut Vec<u8>) {
    out.extend(message(b'Q', &cstr(pick(rng, COPIES))));
    if rng.chance(50) {
        out.extend(message(b'd', b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0"));
    }
    for _ in 0..rng.below(3) {
        let data = if rng.chance(30) { b"1\t2.5\t{a,b}\n".to_vec() } else { noise(rng, 60) };
        out.extend(message(b'd', &data));
    }
    out.extend(message(*pick(rng, b"ccfS"), b"\0"));
}

/// A connection's bytes: startup, then messages, some of them malformed.
pub fn stream(rng: &mut Rng, sql: &str) -> Vec<u8> {
    let mut out = startup();
    for _ in 0..=rng.below(5) {
        match rng.below(10) {
            0..=4 => extended(rng, &mut out),
            5 | 6 => copy(rng, &mut out),
            7 => out.extend(message(b'Q', &cstr(sql))),
            8 => {
                let tag = *pick(rng, b"QPBDECSHFdcfXp\0\xff");
                out.extend(message(tag, &noise(rng, 30)));
            }
            _ => out.extend(message(b'C', &[&[*pick(rng, b"SPx")], name(rng)].concat())),
        }
        if rng.chance(70) {
            out.extend(message(b'S', b""));
        }
    }
    // Past the startup packet more often than in it: a broken one ends the connection.
    let from = if rng.chance(15) { 0 } else { startup().len() };
    if rng.chance(40) {
        for _ in 0..=rng.below(4) {
            let at = from + rng.below(out.len() - from);
            out[at] = *pick(rng, &[0, 1, 0x7f, 0x80, 0xff, b'Q', b'\'']);
        }
    }
    if rng.chance(15) {
        out.truncate(from + rng.below(out.len() - from));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_seed_and_case_give_the_same_input() {
        let seed = "select a, 'x y' from t where b > 1";
        for case in 0..200 {
            let make = || {
                let mut rng = Rng::for_case(7, case);
                (sql(&mut rng, seed, "values (1)", true), stream(&mut rng, seed))
            };
            assert_eq!(make(), make());
        }
    }

    #[test]
    fn mutated_sql_differs_and_keeps_its_size_limit() {
        let seed = "select a, 'x y' from t where b > 1";
        let made: std::collections::BTreeSet<String> =
            (0..500).map(|case| sql(&mut Rng::for_case(1, case), seed, "insert into t values (1)", false)).collect();
        assert!(made.len() > 400, "{}", made.len());
        assert!(made.iter().all(|s| s.len() <= MAX_BYTES));
        assert!(made.iter().any(|s| s.contains("((((((((((")), "deep nesting");
        assert!(sql(&mut Rng::for_case(1, 0), "", "", false).len() <= MAX_BYTES, "nothing to change");
    }

    #[test]
    fn splitting_keeps_every_byte() {
        let text = "select 'it''s', \"A b\", $1::int  -- é\n";
        assert_eq!(split(text).concat(), text);
        assert!(split(text).contains(&"\"A b\"".to_owned()));
    }
}
