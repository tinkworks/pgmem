//! Reading dates and times with a template (`HH24:MI`, `DD Mon YYYY`): `to_timestamp`, `to_date` and jsonpath's
//! `.datetime(template)`. Ported from Postgres' `formatting.c` (`parse_format`, `DCH_from_char`, `do_to_timestamp`,
//! `parse_datetime`): a field that is zero counts as not given, as there.

use crate::calendar::{self, Tm};
use crate::datetime::{END_TIMESTAMP, MIN_TIMESTAMP, USECS_PER_DAY, USECS_PER_SEC};
use crate::{SqlError, SqlResult, Value, code};

/// What a template pattern reads. The ISO variants of a pattern that are read the same way share its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    /// `AD` / `BC`; with periods when true.
    Era(bool),
    /// `AM` / `PM`; with periods when true.
    Meridiem(bool),
    Century,
    DayName,
    DayAbbrev,
    DayOfYear,
    Day,
    Weekday,
    IsoWeekday,
    Fraction(u8),
    Exact,
    Hour24,
    Hour12,
    Week,
    IsoWeek,
    Julian,
    Minute,
    MonthName,
    MonthAbbrev,
    MonthRoman,
    Month,
    Millis,
    Micros,
    Offset,
    Quarter,
    SecondOfDay,
    Second,
    ZoneHour,
    ZoneMinute,
    Zone,
    WeekOfMonth,
    YearComma,
    /// The digits of the pattern.
    Year(u8),
}

/// The calendar a pattern belongs to: a template can't mix the two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Any,
    Gregorian,
    IsoWeek,
}

/// `DCH_keywords`: pattern, key, whether it reads digits, calendar. A pattern comes after the longer ones it starts.
/// They are matched in upper and in lower case, and the names of days and months also capitalized.
const KEYWORDS: &[(&str, Key, bool, Mode)] = &[
    ("A.D.", Key::Era(true), false, Mode::Any),
    ("A.M.", Key::Meridiem(true), false, Mode::Any),
    ("AD", Key::Era(false), false, Mode::Any),
    ("AM", Key::Meridiem(false), false, Mode::Any),
    ("B.C.", Key::Era(true), false, Mode::Any),
    ("BC", Key::Era(false), false, Mode::Any),
    ("CC", Key::Century, true, Mode::Any),
    ("DAY", Key::DayName, false, Mode::Any),
    ("DDD", Key::DayOfYear, true, Mode::Gregorian),
    ("DD", Key::Day, true, Mode::Gregorian),
    ("DY", Key::DayAbbrev, false, Mode::Any),
    ("D", Key::Weekday, true, Mode::Gregorian),
    ("FF1", Key::Fraction(1), true, Mode::Any),
    ("FF2", Key::Fraction(2), true, Mode::Any),
    ("FF3", Key::Fraction(3), true, Mode::Any),
    ("FF4", Key::Fraction(4), true, Mode::Any),
    ("FF5", Key::Fraction(5), true, Mode::Any),
    ("FF6", Key::Fraction(6), true, Mode::Any),
    ("FX", Key::Exact, false, Mode::Any),
    ("HH24", Key::Hour24, true, Mode::Any),
    ("HH12", Key::Hour12, true, Mode::Any),
    ("HH", Key::Hour12, true, Mode::Any),
    ("IDDD", Key::DayOfYear, true, Mode::IsoWeek),
    ("ID", Key::IsoWeekday, true, Mode::IsoWeek),
    ("IW", Key::IsoWeek, true, Mode::IsoWeek),
    ("IYYY", Key::Year(4), true, Mode::IsoWeek),
    ("IYY", Key::Year(3), true, Mode::IsoWeek),
    ("IY", Key::Year(2), true, Mode::IsoWeek),
    ("I", Key::Year(1), true, Mode::IsoWeek),
    ("J", Key::Julian, true, Mode::Any),
    ("MI", Key::Minute, true, Mode::Any),
    ("MM", Key::Month, true, Mode::Gregorian),
    ("MONTH", Key::MonthName, false, Mode::Gregorian),
    ("MON", Key::MonthAbbrev, false, Mode::Gregorian),
    ("MS", Key::Millis, true, Mode::Any),
    ("OF", Key::Offset, false, Mode::Any),
    ("P.M.", Key::Meridiem(true), false, Mode::Any),
    ("PM", Key::Meridiem(false), false, Mode::Any),
    ("Q", Key::Quarter, true, Mode::Any),
    ("RM", Key::MonthRoman, false, Mode::Gregorian),
    ("SSSSS", Key::SecondOfDay, true, Mode::Any),
    ("SSSS", Key::SecondOfDay, true, Mode::Any),
    ("SS", Key::Second, true, Mode::Any),
    ("TZH", Key::ZoneHour, false, Mode::Any),
    ("TZM", Key::ZoneMinute, true, Mode::Any),
    ("TZ", Key::Zone, false, Mode::Any),
    ("US", Key::Micros, true, Mode::Any),
    ("WW", Key::Week, true, Mode::Gregorian),
    ("W", Key::WeekOfMonth, true, Mode::Gregorian),
    ("Y,YYY", Key::YearComma, true, Mode::Gregorian),
    ("YYYY", Key::Year(4), true, Mode::Gregorian),
    ("YYY", Key::Year(3), true, Mode::Gregorian),
    ("YY", Key::Year(2), true, Mode::Gregorian),
    ("Y", Key::Year(1), true, Mode::Gregorian),
];

const MONTHS: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const MONTHS_SHORT: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const DAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
/// December first: `VIII` is found before `V`.
const ROMAN: [&str; 12] = ["XII", "XI", "X", "IX", "VIII", "VII", "VI", "V", "IV", "III", "II", "I"];

#[derive(Clone, Debug)]
struct Field {
    /// The pattern as the template spells it, for errors.
    name: String,
    key: Key,
    digits: bool,
    mode: Mode,
    /// `FM`: read as many digits as there are.
    fill: bool,
    /// `TH`: an ordinal suffix follows.
    ordinal: bool,
}

#[derive(Clone, Debug)]
enum Node {
    Field(Field),
    Text(char),
    /// A space or a separator.
    Separator(char),
}

/// A parsed template.
#[derive(Clone, Debug)]
pub struct Template {
    nodes: Vec<Node>,
    empty: bool,
    /// SQL/JSON's rules: only some separators are allowed, and the whole input must match exactly.
    standard: bool,
}

/// What an input holds, read with a [`Template`].
#[derive(Clone, Copy, Debug)]
pub struct Moment {
    tm: Tm,
    /// Seconds east of UTC, when the template has a zone.
    zone: Option<i32>,
    /// The digits of an `FF1`..`FF6`.
    precision: Option<i32>,
}

/// `isspace` in the C locale.
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

fn is_separator(c: char) -> bool {
    c.is_ascii_graphic() && !c.is_ascii_alphanumeric()
}

fn bad_format(message: impl Into<String>) -> SqlError {
    SqlError::new(code::INVALID_DATETIME_FORMAT, message)
}

fn out_of_range(src: &str) -> SqlError {
    SqlError::new(code::DATETIME_FIELD_OVERFLOW, format!("date/time field value out of range: \"{src}\""))
}

/// The pattern `s` starts with, and its length.
fn keyword(s: &str) -> Option<&'static (&'static str, Key, bool, Mode)> {
    KEYWORDS.iter().find(|(name, key, ..)| {
        let Some(head) = s.get(..name.len()) else { return false };
        let capitalized = || {
            matches!(key, Key::DayName | Key::DayAbbrev | Key::MonthName | Key::MonthAbbrev)
                && head.as_bytes()[0] == name.as_bytes()[0]
                && head.as_bytes()[1..] == name.as_bytes()[1..].to_ascii_lowercase()
        };
        head == *name || head == name.to_ascii_lowercase() || capitalized()
    })
}

impl Template {
    /// Parses a template. `standard` is for SQL/JSON: a separator it doesn't allow is an error, which Postgres raises
    /// also where it ignores an input that doesn't match.
    pub fn parse(format: &str, standard: bool) -> SqlResult<Template> {
        let mut nodes = Vec::new();
        let mut s = format;
        while let Some(first) = s.chars().next() {
            let modifier = ["FM", "fm", "TM", "tm"].iter().find_map(|m| s.strip_prefix(m).map(|rest| (*m, rest)));
            let fill = matches!(modifier, Some(("FM" | "fm", _)));
            let c = match modifier {
                Some((_, rest)) => {
                    s = rest;
                    let Some(c) = s.chars().next() else { break };
                    c
                }
                None => first,
            };
            if let Some(&(name, key, digits, mode)) = keyword(s) {
                let (name, rest) = s.split_at(name.len());
                s = rest;
                let ordinal = s.starts_with("TH") || s.starts_with("th");
                if ordinal || s.starts_with("SP") {
                    s = &s[2..];
                }
                nodes.push(Node::Field(Field { name: name.to_owned(), key, digits, mode, fill, ordinal }));
            } else if c == '"' {
                let mut chars = s[1..].chars();
                while let Some(mut c) = chars.next() {
                    if c == '"' {
                        break;
                    }
                    if c == '\\' {
                        c = chars.next().unwrap_or(c);
                    }
                    nodes.push(Node::Text(c));
                }
                s = chars.as_str();
            } else if standard {
                if !"-./,':; ".contains(c) {
                    return Err(bad_format(format!("invalid datetime format separator: \"{c}\"")));
                }
                nodes.push(Node::Separator(c));
                s = &s[1..];
            } else {
                // A backslash is only special before a double quote.
                let c = if s.starts_with("\\\"") {
                    s = &s[1..];
                    '"'
                } else {
                    c
                };
                nodes.push(if is_separator(c) || u8::try_from(c).is_ok_and(is_space) { Node::Separator(c) } else { Node::Text(c) });
                s = &s[c.len_utf8()..];
            }
        }
        Ok(Template { nodes, empty: format.is_empty(), standard })
    }

    /// Reads `src` (`do_to_timestamp`).
    pub fn read(&self, src: &str) -> SqlResult<Moment> {
        let mut fields = Fields::default();
        if !self.empty {
            self.scan(src, &mut fields)?;
        }
        fields.moment(src)
    }

    /// Reads `src` as the type the template's fields make (`parse_datetime`): the value and its zone, in seconds east
    /// (0 for a type without one).
    pub fn read_value(&self, src: &str) -> SqlResult<(Value, i32)> {
        let m = self.read(src)?;
        let (dated, timed, zoned) = self.parts();
        let range = |ty: &str| SqlError::new(code::DATETIME_FIELD_OVERFLOW, format!("{ty} out of range"));
        let missing = |ty: &str| bad_format(format!("missing time zone in input string for type {ty}"));
        let precision = m.precision.unwrap_or(-1);
        let round = |t: i64| crate::typmod::round_micros(t, precision);
        Ok(match (dated, timed, zoned) {
            (true, true, true) => {
                let zone = m.zone.ok_or_else(|| missing("timestamptz"))?;
                (Value::Timestamptz(round(m.timestamp(zone).ok_or_else(|| range("timestamptz"))?)), zone)
            }
            (true, true, false) => (Value::Timestamp(round(m.timestamp(0).ok_or_else(|| range("timestamp"))?)), 0),
            (true, false, true) => return Err(bad_format("datetime format is zoned but not timed")),
            (true, false, false) => (Value::Date(m.date(src)?), 0),
            (false, true, true) => {
                let zone = m.zone.ok_or_else(|| missing("timetz"))?;
                (Value::TimeTz(round(m.time()), zone), zone)
            }
            (false, true, false) => (Value::Time(round(m.time())), 0),
            (false, false, _) => return Err(bad_format("datetime format is not dated and not timed")),
        })
    }

    /// Whether the template has fields of a date, a time and a zone (`DCH_datetime_type`, which leaves out `IW`).
    fn parts(&self) -> (bool, bool, bool) {
        let (mut dated, mut timed, mut zoned) = (false, false, false);
        for node in &self.nodes {
            let Node::Field(f) = node else { continue };
            match f.key {
                Key::Exact | Key::IsoWeek => {}
                Key::Meridiem(_)
                | Key::Hour12
                | Key::Hour24
                | Key::Minute
                | Key::Second
                | Key::Millis
                | Key::Micros
                | Key::Fraction(_)
                | Key::SecondOfDay => timed = true,
                Key::Zone | Key::Offset | Key::ZoneHour | Key::ZoneMinute => zoned = true,
                _ => dated = true,
            }
        }
        (dated, timed, zoned)
    }

    /// Whether the field at `i` ends at something that isn't a digit (`is_next_separator`).
    fn ends_field(&self, i: usize) -> bool {
        match self.nodes.get(i + 1) {
            None => true,
            Some(Node::Field(next)) => !next.digits,
            Some(Node::Text(c) | Node::Separator(c)) => !c.is_ascii_digit(),
        }
    }

    /// `DCH_from_char`.
    fn scan(&self, src: &str, out: &mut Fields) -> SqlResult<()> {
        let mut input = Input { src, pos: 0 };
        let mut exact = self.standard;
        // Characters skipped beyond those the template has.
        let mut extra = 0i32;
        let mut nodes = self.nodes.iter().enumerate();
        while !input.rest().is_empty() {
            let Some((i, node)) = nodes.next() else { break };
            let field = if let Node::Field(f) = node { Some(f) } else { None };
            if !exact && field.map_or(i == 0, |f| f.key != Key::Exact) {
                extra += input.skip_spaces();
            }
            match node {
                Node::Separator(c) => {
                    if self.standard {
                        if !input.eat(*c) {
                            return Err(bad_format(format!("unmatched format separator \"{c}\"")));
                        }
                    } else if exact {
                        input.skip_char();
                    } else {
                        extra -= 1;
                        if input.rest().starts_with(|c| is_separator(c) || u8::try_from(c).is_ok_and(is_space)) {
                            input.skip_char();
                            extra += 1;
                        }
                    }
                }
                Node::Text(c) => {
                    if self.standard {
                        if !input.eat(*c) {
                            return Err(bad_format(format!("unmatched format character \"{c}\"")));
                        }
                    } else if !exact && extra > 0 {
                        // It was skipped before, and this one can be part of a field.
                        extra -= 1;
                    } else {
                        input.skip_char();
                    }
                }
                Node::Field(f) => {
                    out.set_mode(f.mode)?;
                    if f.key == Key::Exact {
                        exact = true;
                    } else {
                        let greedy = f.fill || f.ordinal || self.ends_field(i);
                        read_field(f, greedy, extra, &mut input, out)?;
                    }
                    if !exact {
                        extra = input.skip_spaces();
                    }
                }
            }
        }
        if self.standard {
            if nodes.next().is_some() {
                return Err(bad_format("input string is too short for datetime format"));
            }
            input.skip_spaces();
            if !input.rest().is_empty() {
                return Err(bad_format("trailing characters remain in input string after datetime format"));
            }
        }
        Ok(())
    }
}

/// The input and how far it is read; `pos` is always at a character.
struct Input<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Input<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_char(&mut self) {
        self.pos += self.rest().chars().next().map_or(0, char::len_utf8);
    }

    fn eat(&mut self, c: char) -> bool {
        let found = self.rest().starts_with(c);
        if found {
            self.pos += c.len_utf8();
        }
        found
    }

    fn skip_spaces(&mut self) -> i32 {
        let n = self.rest().bytes().take_while(|b| is_space(*b)).count();
        self.pos += n;
        i32::try_from(n).unwrap_or(i32::MAX)
    }

    /// `from_char_parse_int_len`: the number and the characters it took, spaces before it included.
    fn int(&mut self, field: &Field, len: usize, greedy: bool) -> SqlResult<(i32, usize)> {
        const HINT: &str = "If your source string is not fixed-width, try using the \"FM\" modifier.";
        let name = &field.name;
        let start = self.pos;
        self.skip_spaces();
        let rest = self.rest().as_bytes();
        let fixed = &rest[..len.min(rest.len())];
        let invalid = || bad_format(format!("invalid value \"{}\" for \"{name}\"", String::from_utf8_lossy(fixed)));
        let value = if greedy {
            let (value, used) = strtol(rest);
            self.pos = if used == 0 { start } else { self.pos + used };
            value
        } else {
            if fixed.len() < len {
                return Err(bad_format(format!("source string too short for \"{name}\" formatting field"))
                    .with_detail(format!("Field requires {len} characters, but only {} remain.", fixed.len()))
                    .with_hint(HINT));
            }
            let (value, used) = strtol(fixed);
            if used > 0 && used < len {
                return Err(invalid()
                    .with_detail(format!("Field requires {len} characters, but only {used} could be parsed."))
                    .with_hint(HINT));
            }
            self.pos += used;
            value
        };
        if self.pos == start {
            return Err(invalid().with_detail("Value must be an integer."));
        }
        let value = value.and_then(|v| i32::try_from(v).ok()).ok_or_else(|| {
            SqlError::new(code::DATETIME_FIELD_OVERFLOW, format!("value for \"{name}\" in source string is out of range"))
                .with_detail(format!("Value must be in the range {} to {}.", i32::MIN, i32::MAX))
        })?;
        Ok((value, self.pos - start))
    }

    /// `from_char_seq_search`: the index of the first of `names` the input starts with, in any case.
    fn name(&mut self, names: &[&str], field: &Field) -> SqlResult<i32> {
        let rest = self.rest();
        let found = names.iter().position(|n| rest.get(..n.len()).is_some_and(|head| head.eq_ignore_ascii_case(n)));
        let Some(i) = found else {
            let word = rest.split(|c| u8::try_from(c).is_ok_and(is_space)).next().unwrap_or("");
            return Err(bad_format(format!("invalid value \"{word}\" for \"{}\"", field.name))
                .with_detail("The given value did not match any of the allowed values for this field."));
        };
        self.pos += names[i].len();
        Ok(i32::try_from(i).unwrap_or(0))
    }

    /// `sscanf`'s `%d` with a width: the number, if there is one.
    fn scan_int(&mut self, width: usize) -> Option<i64> {
        self.skip_spaces();
        let rest = self.rest().as_bytes();
        let (value, used) = strtol(&rest[..width.min(rest.len())]);
        self.pos += used;
        if used == 0 { None } else { value }
    }
}

/// C's `strtol`, without leading spaces: the number (`None` when it doesn't fit) and the bytes it takes (0 for no number).
fn strtol(s: &[u8]) -> (Option<i64>, usize) {
    let sign = usize::from(matches!(s.first(), Some(b'-' | b'+')));
    let digits = s[sign..].iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return (Some(0), 0);
    }
    let end = sign + digits;
    (std::str::from_utf8(&s[..end]).ok().and_then(|t| t.parse().ok()), end)
}

/// The fields of `TmFromChar`; 0 is "not given".
#[derive(Default)]
struct Fields {
    iso_week: Option<bool>,
    clock12: bool,
    hour: i32,
    pm: i32,
    minute: i32,
    second: i32,
    second_of_day: i32,
    weekday: i32,
    day: i32,
    day_of_year: i32,
    month: i32,
    millis: i32,
    micros: i32,
    year: i32,
    year_digits: u8,
    bc: i32,
    week: i32,
    week_of_month: i32,
    century: i32,
    julian: i32,
    /// The digits of an `FF` pattern.
    precision: i32,
    /// The sign of `zone_hour` and `zone_minute`.
    zone_sign: i32,
    zone_hour: i32,
    zone_minute: i32,
    /// The offset of a zone abbreviation, seconds east.
    abbreviation: Option<i32>,
}

/// `from_char_set_int`: a field given twice must have the same value.
fn set(dest: &mut i32, value: i32, field: &Field) -> SqlResult<()> {
    if *dest != 0 && *dest != value {
        return Err(bad_format(format!("conflicting values for \"{}\" field in formatting string", field.name))
            .with_detail("This value contradicts a previous setting for the same field type."));
    }
    *dest = value;
    Ok(())
}

/// Reads the input of one pattern. `extra` counts the characters skipped before it that the template doesn't have.
fn read_field(f: &Field, greedy: bool, extra: i32, input: &mut Input, out: &mut Fields) -> SqlResult<()> {
    let dest = match f.key {
        Key::Exact => return Ok(()),
        Key::Era(long) => {
            let names: &[&str] = if long { &["a.d.", "b.c."] } else { &["ad", "bc"] };
            return set(&mut out.bc, input.name(names, f)?, f);
        }
        Key::Meridiem(long) => {
            let names: &[&str] = if long { &["a.m.", "p.m."] } else { &["am", "pm"] };
            set(&mut out.pm, input.name(names, f)?, f)?;
            out.clock12 = true;
            return Ok(());
        }
        Key::MonthName => return set(&mut out.month, input.name(&MONTHS, f)? + 1, f),
        Key::MonthAbbrev => return set(&mut out.month, input.name(&MONTHS_SHORT, f)? + 1, f),
        Key::MonthRoman => return set(&mut out.month, 12 - input.name(&ROMAN, f)?, f),
        Key::DayName | Key::DayAbbrev => {
            let day = input.name(if f.key == Key::DayName { &DAYS } else { &DAYS_SHORT }, f)?;
            set(&mut out.weekday, day, f)?;
            out.weekday += 1;
            return Ok(());
        }
        Key::Zone | Key::Offset | Key::ZoneHour | Key::ZoneMinute => return read_zone(f, greedy, extra, input, out),
        Key::YearComma => {
            let text = input.rest();
            let read = (input.scan_int(usize::MAX), input.eat(',').then(|| input.scan_int(3)).flatten());
            let (Some(thousands), Some(rest)) = read else {
                return Err(bad_format(format!("invalid value \"{text}\" for \"Y,YYY\"")));
            };
            let year = thousands.checked_mul(1000).and_then(|y| y.checked_add(rest)).and_then(|y| i32::try_from(y).ok());
            let year =
                year.ok_or_else(|| SqlError::new(code::DATETIME_FIELD_OVERFLOW, "value for \"Y,YYY\" in source string is out of range"))?;
            set(&mut out.year, year, f)?;
            out.year_digits = 4;
            None
        }
        Key::Quarter => {
            input.int(f, 1, greedy)?;
            None
        }
        Key::Century => Some((&mut out.century, 2)),
        Key::DayOfYear => Some((&mut out.day_of_year, 3)),
        Key::Day => Some((&mut out.day, 2)),
        Key::Weekday | Key::IsoWeekday => Some((&mut out.weekday, 1)),
        Key::Hour12 | Key::Hour24 => Some((&mut out.hour, 2)),
        Key::Week | Key::IsoWeek => Some((&mut out.week, 2)),
        Key::Julian => Some((&mut out.julian, 1)),
        Key::Minute => Some((&mut out.minute, 2)),
        Key::Month => Some((&mut out.month, 2)),
        Key::Millis => Some((&mut out.millis, 3)),
        Key::Micros => Some((&mut out.micros, 6)),
        Key::Fraction(n) => {
            out.precision = i32::from(n);
            Some((&mut out.micros, usize::from(n)))
        }
        Key::SecondOfDay => Some((&mut out.second_of_day, f.name.len())),
        Key::Second => Some((&mut out.second, 2)),
        Key::WeekOfMonth => Some((&mut out.week_of_month, 1)),
        Key::Year(n) => Some((&mut out.year, usize::from(n))),
    };
    if let Some((dest, len)) = dest {
        let (value, taken) = input.int(f, len, greedy)?;
        set(dest, value, f)?;
        // The digits of a fraction are its first ones: `.25` is 250 ms.
        let scale = |digits: usize| 10i32.pow(u32::try_from(digits.saturating_sub(taken)).unwrap_or(0));
        match f.key {
            Key::Millis => *dest = dest.saturating_mul(scale(3)),
            Key::Micros | Key::Fraction(_) => *dest = dest.saturating_mul(scale(6)),
            // Sunday is 1.
            Key::IsoWeekday => *dest = if value >= 7 { 1 } else { value + 1 },
            Key::Hour12 => out.clock12 = true,
            Key::Year(n) => {
                if n < 4 && taken < 4 {
                    *dest = full_year(value);
                }
                out.year_digits = n;
            }
            _ => {}
        }
    }
    if f.ordinal {
        input.skip_char();
        input.skip_char();
    }
    Ok(())
}

fn read_zone(f: &Field, greedy: bool, extra: i32, input: &mut Input, out: &mut Fields) -> SqlResult<()> {
    if f.key == Key::ZoneMinute {
        if out.zone_sign == 0 {
            out.zone_sign = 1;
        }
        let (minute, _) = input.int(f, 2, greedy)?;
        return set(&mut out.zone_minute, minute, f);
    }
    if f.key == Key::Zone {
        // `DecodeTimezoneAbbrevPrefix`: the longest abbreviation the letters start with.
        let rest = input.rest();
        let letters = rest.bytes().take(10).take_while(u8::is_ascii_alphabetic).count();
        if let Some((len, (east, _))) = (1..=letters).rev().find_map(|n| Some((n, crate::zone::abbreviation(&rest[..n])?))) {
            out.abbreviation = Some(east);
            out.zone_sign = 0;
            input.pos += len;
            return Ok(());
        }
        if letters > 0 {
            return Err(
                bad_format(format!("invalid value \"{rest}\" for \"{}\"", f.name)).with_detail("Time zone abbreviation is not recognized.")
            );
        }
    }
    out.zone_sign = match input.rest().as_bytes().first() {
        Some(sign @ (b'+' | b'-' | b' ')) => {
            input.pos += 1;
            if *sign == b'-' { -1 } else { 1 }
        }
        // The minus can have been skipped as a separator.
        _ if extra > 0 && input.src[..input.pos].ends_with('-') => -1,
        _ => 1,
    };
    let (hour, _) = input.int(f, 2, greedy)?;
    set(&mut out.zone_hour, hour, f)?;
    if f.key != Key::ZoneHour && input.eat(':') {
        let (minute, _) = input.int(f, 2, greedy)?;
        set(&mut out.zone_minute, minute, f)?;
    }
    Ok(())
}

/// `adjust_partial_year_to_2020`: the year nearest to 2020 that ends in these digits.
fn full_year(year: i32) -> i32 {
    match year {
        ..70 => year.saturating_add(2000),
        70..100 => year + 1900,
        100..520 => year + 2000,
        520..1000 => year + 1000,
        _ => year,
    }
}

/// The first day of an ISO week, as a Julian day (`isoweek2j`).
fn iso_week_start(year: i32, week: i64) -> i64 {
    let day4 = calendar::date2j(year, 1, 4);
    (week - 1) * 7 + day4 - i64::from(calendar::j2day(day4 - 1))
}

impl Fields {
    fn set_mode(&mut self, mode: Mode) -> SqlResult<()> {
        if mode == Mode::Any {
            return Ok(());
        }
        let iso = mode == Mode::IsoWeek;
        if *self.iso_week.get_or_insert(iso) != iso {
            return Err(bad_format("invalid combination of date conventions")
                .with_hint("Do not mix Gregorian and ISO week date conventions in a formatting template."));
        }
        Ok(())
    }

    /// The year (0 is 1 BC), when the input has one or a century.
    fn full_year(&self) -> Option<i64> {
        let year = i64::from(self.year);
        let century = i64::from(if self.bc == 0 { self.century } else { -self.century.max(-i32::MAX) });
        if year == 0 {
            // The first year of the century.
            return match century {
                0 => None,
                1.. => Some((century - 1) * 100 + 1),
                _ => Some(century * 100 + 1),
            };
        }
        if century != 0 && self.year_digits <= 2 {
            return Some(match (year % 100, century) {
                (0, 0..) => century * 100,
                (0, _) => century * 100 + 1,
                (y, 0..) => y + (century - 1) * 100,
                (y, _) => (century + 1) * 100 - y + 1,
            });
        }
        let year = if self.bc == 0 { year } else { -year };
        Some(if year < 0 { year + 1 } else { year })
    }

    /// The second half of `do_to_timestamp`: a date and time from the fields.
    fn moment(&self, src: &str) -> SqlResult<Moment> {
        let range = || out_of_range(src);
        let given = |field: i32, default: i32| if field == 0 { default } else { field };
        let of_day = self.second_of_day;
        let mut hour = given(self.hour, of_day / 3600);
        let minute = given(self.minute, of_day % 3600 / 60);
        let second = given(self.second, of_day % 60);
        if self.clock12 {
            if !(1..=12).contains(&hour) {
                return Err(bad_format(format!("hour \"{hour}\" is invalid for the 12-hour clock"))
                    .with_hint("Use the 24-hour clock, or give an hour between 1 and 12."));
            }
            hour = hour % 12 + if self.pm == 0 { 0 } else { 12 };
        }

        let year = self.full_year();
        let mut has_year = year.is_some();
        let mut date = (i32::try_from(year.unwrap_or(0)).map_err(|_| range())?, 1, 1);
        let (mut has_month, mut has_day) = (false, false);
        let mut julian = None;
        let mut day_of_year = i64::from(self.day_of_year);
        let iso = self.iso_week == Some(true);
        if self.julian != 0 {
            julian = Some(i64::from(self.julian));
        }
        let ymd = |j: i64| {
            let (y, m, d) = calendar::j2date(j);
            (y, i64::from(m), i64::from(d))
        };
        if let Some(j) = julian {
            date = ymd(j);
        }
        if self.week != 0 {
            let week = i64::from(self.week);
            if iso {
                // Monday, without a day of the week.
                let day = match self.weekday {
                    0 => 0,
                    2.. => i64::from(self.weekday) - 2,
                    _ => 6,
                };
                let j = iso_week_start(date.0, week) + day;
                julian = Some(j);
                date = ymd(j);
            } else {
                day_of_year = (week - 1) * 7 + 1;
            }
        }
        if julian.is_some() {
            (has_year, has_month, has_day) = (true, true, true);
        }
        let day = if self.week_of_month == 0 { i64::from(self.day) } else { (i64::from(self.week_of_month) - 1) * 7 + 1 };
        if day != 0 {
            date.2 = day;
            has_day = true;
        }
        if self.month != 0 {
            date.1 = i64::from(self.month);
            has_month = true;
        }
        if day_of_year != 0 && (date.1 <= 1 || date.2 <= 1) {
            if date.0 == 0 && self.bc == 0 {
                return Err(bad_format("cannot calculate day of year without year information"));
            }
            if iso {
                date = ymd(iso_week_start(date.0, 1) - 1 + day_of_year);
                has_year = true;
            } else {
                // The month the day is in, and the day in that month; past the year's end it is out of range below.
                let (mut month, mut left) = (1, day_of_year);
                while month <= 12 && left > i64::from(calendar::days_in_month(date.0, month)) {
                    left -= i64::from(calendar::days_in_month(date.0, month));
                    month += 1;
                }
                if date.1 <= 1 {
                    date.1 = i64::from(month);
                }
                if date.2 <= 1 {
                    date.2 = left;
                }
            }
            (has_month, has_day) = (true, true);
        }

        let micros = i64::from(self.millis) * 1000 + i64::from(self.micros);
        // `ValidateDate`: a day is only checked against its month when the year is known too.
        let (year, month, day) = date;
        if (has_month && !(1..=12).contains(&month)) || (has_day && !(1..=31).contains(&day)) {
            return Err(range());
        }
        let unsigned = |v: i64| u32::try_from(v).map_err(|_| range());
        let (month, day) = (unsigned(month)?, unsigned(day)?);
        if has_year && has_month && has_day && day > calendar::days_in_month(year, month) {
            return Err(range());
        }
        if !(0..24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) || !(0..USECS_PER_SEC).contains(&micros) {
            return Err(range());
        }
        let zone = if self.zone_sign == 0 {
            self.abbreviation
        } else {
            if !(0..=15).contains(&self.zone_hour) || !(0..60).contains(&self.zone_minute) {
                return Err(SqlError::new(
                    code::INVALID_TIME_ZONE_DISPLACEMENT_VALUE,
                    format!("time zone displacement out of range: \"{src}\""),
                ));
            }
            Some(self.zone_sign * (self.zone_hour * 60 + self.zone_minute) * 60)
        };
        Ok(Moment {
            tm: Tm {
                year,
                month,
                day,
                hour: unsigned(i64::from(hour))?,
                minute: unsigned(i64::from(minute))?,
                second: unsigned(i64::from(second))?,
                micros: unsigned(micros)?,
            },
            zone,
            precision: (self.precision != 0).then_some(self.precision),
        })
    }
}

fn in_range(t: &i64) -> bool {
    (MIN_TIMESTAMP..END_TIMESTAMP).contains(t)
}

impl Moment {
    /// The time of day, in microseconds.
    fn time(&self) -> i64 {
        let tm = &self.tm;
        i64::from((tm.hour * 60 + tm.minute) * 60 + tm.second) * USECS_PER_SEC + i64::from(tm.micros)
    }

    /// Microseconds since 2000 of the local time; `None` only on overflow.
    fn local(&self) -> Option<i64> {
        let days = calendar::days_from_ymd(self.tm.year, self.tm.month, self.tm.day);
        days.checked_mul(USECS_PER_DAY)?.checked_add(self.time())
    }

    /// Microseconds since 2000 of the time `east` seconds east of UTC; `None` outside the range of timestamps.
    fn timestamp(&self, east: i32) -> Option<i64> {
        self.local()?.checked_sub(i64::from(east) * USECS_PER_SEC).filter(in_range)
    }

    /// The same in the session's zone. Only the UTC time has to be in range, as in `tm2timestamp`.
    fn session_timestamp(&self) -> Option<i64> {
        self.local().map(crate::zone::from_local).filter(in_range)
    }

    /// Days since 2000. `src` is for the error.
    fn date(&self, src: &str) -> SqlResult<i32> {
        /// The day after the last date, 5874897-12-31.
        const END_JULIAN: i64 = 2_147_483_494;
        let days = calendar::days_from_ymd(self.tm.year, self.tm.month, self.tm.day);
        (-calendar::POSTGRES_EPOCH_JDATE..END_JULIAN - calendar::POSTGRES_EPOCH_JDATE)
            .contains(&days)
            .then(|| i32::try_from(days).ok())
            .flatten()
            .ok_or_else(|| SqlError::new(code::DATETIME_FIELD_OVERFLOW, format!("date out of range: \"{src}\"")))
    }
}

/// `to_timestamp(text, text)`: without a zone in the template, the time is in the session's.
pub fn to_timestamp(src: &str, format: &str) -> SqlResult<i64> {
    let m = Template::parse(format, false)?.read(src)?;
    let t = m
        .zone
        .map_or_else(|| m.session_timestamp(), |zone| m.timestamp(zone))
        .ok_or_else(|| SqlError::new(code::DATETIME_FIELD_OVERFLOW, "timestamp out of range"))?;
    Ok(crate::typmod::round_micros(t, m.precision.unwrap_or(-1)))
}

/// `to_date(text, text)`.
pub fn to_date(src: &str, format: &str) -> SqlResult<i32> {
    Template::parse(format, false)?.read(src)?.date(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(src: &str, format: &str) -> Result<String, String> {
        let t = Template::parse(format, true).map_err(|e| e.message.to_string())?;
        let (v, _) = t.read_value(src).map_err(|e| e.message.to_string())?;
        Ok(crate::text::encode(&v, &v.natural_type()).expect("text"))
    }

    #[test]
    fn the_fields_make_the_type() {
        let ok = |s: &str| Ok(s.to_owned());
        assert_eq!(value("2026-06-01", "yyyy-mm-dd"), ok("2026-06-01"));
        assert_eq!(value("12:30", "HH24:MI"), ok("12:30:00"));
        assert_eq!(value("12:30 -05:30", "HH24:MI TZ"), ok("12:30:00-05:30"));
        assert_eq!(value("01 Jun 2026 02:03 PM", "DD Mon YYYY HH:MI AM"), ok("2026-06-01 14:03:00"));
        assert_eq!(value("2026-06-01 12:30:00+02", "YYYY-MM-DD HH24:MI:SSTZ"), ok("2026-06-01 10:30:00+00"));
        assert_eq!(value("2026-23-1", "IYYY-IW-ID"), ok("2026-06-01"));
    }

    #[test]
    fn standard_templates_match_exactly() {
        let err = |s: &str| Err(s.to_owned());
        assert_eq!(value("2026/06/01", "yyyy-mm-dd"), err("unmatched format separator \"-\""));
        assert_eq!(value("2026-06", "yyyy-mm-dd"), err("input string is too short for datetime format"));
        assert_eq!(value("2026-06-01x", "yyyy-mm-dd"), err("trailing characters remain in input string after datetime format"));
        assert_eq!(value("2026", "yyyy_mm"), err("invalid datetime format separator: \"_\""));
        assert_eq!(value("+03", "TZH"), err("datetime format is not dated and not timed"));
        assert_eq!(value("", ""), err("datetime format is not dated and not timed"));
        assert_eq!(value("2026 +03", "YYYY TZH"), err("datetime format is zoned but not timed"));
    }

    #[test]
    fn characters_of_several_bytes() {
        assert_eq!(value("2026", "yyyy中"), Err("invalid datetime format separator: \"中\"".into()));
        assert_eq!(value("2026é", "yyyy\"é\""), Ok("2026-01-01".into()));
        assert_eq!(value("é6", "DD").map_err(|e| e.starts_with("invalid value")), Err(true));
        assert_eq!(to_date("2026é06", "yyyy中mm").ok(), to_date("2026-06", "yyyy-mm").ok());
    }

    #[test]
    fn years_out_of_range_are_errors() {
        assert_eq!(to_timestamp("2147483647", "YYYY").expect_err("year").message, "timestamp out of range");
        assert_eq!(to_date("2147483647", "YYYY").expect_err("year").message, "date out of range: \"2147483647\"");
        assert_eq!(to_date("99999999999", "YYYY").expect_err("year").code, "22008");
        assert!(to_date("-2147483648", "YYYY").is_err());
    }
}
