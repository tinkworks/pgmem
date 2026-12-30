//! The fields `to_char(interval, template)` prints.
//!
//! An interval is no date: its fields have a sign, a month or day can be 0, and hours go past 24.
//! The ISO and Julian patterns still run PostgreSQL's date arithmetic on them (`date2j`,
//! `date2isoweek`), in C's truncating, wrapping `int`s: use this module's, not `calendar`'s.

use super::datetime::ROMAN;
use pgmem_types::datetime::{Interval, USECS_PER_HOUR, USECS_PER_MINUTE, USECS_PER_SEC};
use pgmem_types::{SqlError, SqlResult, code};

/// PostgreSQL's `struct pg_itm`, whose fields all have the sign of the part they come from.
pub struct IntervalFields {
    year: i32,
    month: i32,
    day: i32,
    hour: i64,
    minute: i64,
    second: i64,
    micros: i64,
}

impl From<&Interval> for IntervalFields {
    fn from(i: &Interval) -> Self {
        IntervalFields {
            year: i.months / 12,
            month: i.months % 12,
            day: i.days,
            hour: i.micros / USECS_PER_HOUR,
            minute: i.micros % USECS_PER_HOUR / USECS_PER_MINUTE,
            second: i.micros % USECS_PER_MINUTE / USECS_PER_SEC,
            micros: i.micros % USECS_PER_SEC,
        }
    }
}

impl IntervalFields {
    /// The text of template pattern `pat`, and the number a `TH` suffix counts.
    pub fn piece(&self, pat: &str, fill: bool) -> SqlResult<(String, Option<i64>)> {
        // A negative field is one place wider, for its sign. The field decides, not the number
        // printed: `YYY` of -1000 years is `0000`.
        let signed = |field: i64, v: i64, width: usize| {
            let width = if field < 0 { width + 1 } else { width };
            (if fill { format!("{v:0width$}") } else { v.to_string() }, Some(v))
        };
        let padded = |v: i64, width: usize| signed(0, v, width);
        let plain = |v: i64| (v.to_string(), Some(v));
        let year = i64::from(self.year);
        let iso_year = || i64::from(iso_year(self.year, self.month, self.day));
        let half_day = self.hour % 24 >= 12;
        Ok(match pat.to_ascii_uppercase().as_str() {
            "HH24" => signed(self.hour, self.hour, 2),
            "HH12" | "HH" => signed(self.hour, if self.hour % 12 == 0 { 12 } else { self.hour % 12 }, 2),
            "MI" => signed(self.minute, self.minute, 2),
            "SS" => signed(self.second, self.second, 2),
            // Neither widens for a sign nor heeds FM.
            "MS" => (format!("{:03}", self.micros / 1000), Some(self.micros / 1000)),
            "US" => (format!("{:06}", self.micros), Some(self.micros)),
            "SSSS" | "SSSSS" => plain(self.hour * 3600 + self.minute * 60 + self.second),
            "AM" | "PM" => ((if half_day { "PM" } else { "AM" }).to_owned(), None),
            "A.M." | "P.M." => ((if half_day { "P.M." } else { "A.M." }).to_owned(), None),
            "Y,YYY" => (format!("{},{:03}", year / 1000, year % 1000), Some(year)),
            "YYYY" => signed(year, year, 4),
            "YYY" => signed(year, year % 1000, 3),
            "YY" => signed(year, year % 100, 2),
            "Y" => plain(year % 10),
            "IYYY" => signed(year, iso_year(), 4),
            "IYY" => signed(year, iso_year() % 1000, 3),
            "IY" => signed(year, iso_year() % 100, 2),
            "I" => plain(iso_year() % 10),
            "CC" => signed(year / 100, year / 100, 2),
            "MM" => signed(self.month.into(), self.month.into(), 2),
            "DD" => padded(self.day.into(), 2),
            "DDD" => padded(self.days().into(), 3),
            "IDDD" => padded(iso_year_day(self.year, self.month, self.day).into(), 3),
            "WW" => padded((self.days().wrapping_sub(1) / 7 + 1).into(), 2),
            "IW" => padded(iso_week(self.year, self.month, self.day).into(), 2),
            "W" => plain((self.day.wrapping_sub(1) / 7 + 1).into()),
            "J" => plain(date2j(self.year, self.month, self.day).into()),
            "Q" if self.month == 0 => (String::new(), None),
            "Q" => plain(((self.month - 1) / 3 + 1).into()),
            "RM" => {
                let Some(name) = self.roman_month() else { return Ok((String::new(), None)) };
                let name = if pat == "rm" { name.to_lowercase() } else { name.to_owned() };
                (if fill { format!("{name:<4}") } else { name }, None)
            }
            // The era, the names of months and days, the day of the week and the time zone.
            _ => {
                return Err(SqlError::new(code::INVALID_DATETIME_FORMAT, "invalid format specification for an interval value")
                    .with_hint("Intervals are not tied to specific calendar dates."));
            }
        })
    }

    /// The years, months and days in days, with months of 30 (`tm_yday` in PostgreSQL).
    fn days(&self) -> i32 {
        (self.year.wrapping_mul(12).wrapping_add(self.month)).wrapping_mul(30).wrapping_add(self.day)
    }

    /// Negative months count back from December; whole years are month XII, or I when negative.
    fn roman_month(&self) -> Option<&'static str> {
        let month = match self.month {
            0 if self.year == 0 => return None,
            0 if self.year > 0 => 12,
            0 => 1,
            m if m < 0 => 13 + m,
            m => m,
        };
        ROMAN.get(usize::try_from(month - 1).ok()?).copied()
    }
}

fn date2j(year: i32, month: i32, day: i32) -> i32 {
    let (y, m) = if month > 2 { (year.wrapping_add(4800), month + 1) } else { (year.wrapping_add(4799), month + 13) };
    let century = y / 100;
    y.wrapping_mul(365).wrapping_sub(32167).wrapping_add(y / 4 - century + century / 4).wrapping_add(7834 * m / 256).wrapping_add(day)
}

/// The Julian day of the Monday that starts ISO year `year`.
fn iso_year_start(year: i32) -> i32 {
    let day4 = date2j(year, 1, 4);
    day4.wrapping_sub(day4.rem_euclid(7))
}

/// `date2isoyear` and `date2isoweek`.
fn iso_year_week(year: i32, month: i32, day: i32) -> (i32, i32) {
    let date = date2j(year, month, day);
    let week_in = |start: i32| date.wrapping_sub(start) / 7 + 1;
    let start = iso_year_start(year);
    let (iso, week) = if date < start { (year - 1, week_in(iso_year_start(year - 1))) } else { (year, week_in(start)) };
    let next = iso_year_start(year + 1);
    if week >= 52 && date >= next { (iso + 1, week_in(next)) } else { (iso, week) }
}

fn iso_year(year: i32, month: i32, day: i32) -> i32 {
    iso_year_week(year, month, day).0
}

fn iso_week(year: i32, month: i32, day: i32) -> i32 {
    iso_year_week(year, month, day).1
}

/// `date2isoyearday`.
fn iso_year_day(year: i32, month: i32, day: i32) -> i32 {
    date2j(year, month, day).wrapping_sub(iso_year_start(iso_year(year, month, day))).wrapping_add(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(months: i32, days: i32, micros: i64, pat: &str) -> String {
        IntervalFields::from(&Interval { months, days, micros }).piece(pat, true).expect("piece").0
    }

    #[test]
    fn a_sign_widens_by_the_field_it_comes_from() {
        assert_eq!(piece(-56, 0, 0, "YYYY"), "-0004");
        assert_eq!(piece(-12_000, 0, 0, "YYY"), "0000");
        assert_eq!(piece(-3000, 0, 0, "CC"), "-02");
        // Days don't widen.
        assert_eq!(piece(0, -3, 0, "DD"), "-3");
        assert_eq!(piece(0, 0, -12 * USECS_PER_HOUR, "HH12"), "012");
        assert_eq!(piece(0, 0, -5000, "MS"), "-05");
    }

    #[test]
    fn iso_and_julian_patterns_wrap_at_the_ends_of_the_range() {
        for (months, days) in [(i32::MIN, i32::MIN), (i32::MAX, i32::MAX), (i32::MIN, i32::MAX), (i32::MAX, i32::MIN)] {
            for pat in ["J", "IYYY", "IW", "IDDD", "DDD", "WW", "W", "Q", "RM", "SSSS"] {
                piece(months, days, i64::MIN + 1, pat);
            }
        }
    }
}
