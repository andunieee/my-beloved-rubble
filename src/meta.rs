//! What the user says about a blob, besides its names: free-text tags, the
//! date its content is from, and structured fields (`name = value`). They
//! belong to the blob (its content), not to a path, and are kept in the
//! database ([`crate::db::BlobMeta`]), so they sync with the rest.
//!
//! This module reads and writes them as people type them: a date is any of
//!
//! ```text
//! 2019                  the whole year
//! 2019-05               the whole month
//! 2019-05-03            the whole day
//! 2019-05-03 14:30      that minute (or 2019-05-03T14:30)
//! 2019-05-03 14:30:15   that second
//! @1556893815           unix seconds
//! ```
//!
//! all in UTC, and stored as the middle of the span written, give or take
//! half of it ([`BlobDate`]): "2019" is mid-2019 ± half a year. Any other
//! uncertainty follows the moment: `2019-05-03 14:30 ±2h` (in `s`, `min`,
//! `h` or `d`; `+-` works too), which is also how [`format_date`] writes
//! dates that aren't a whole span.

use crate::db::BlobDate;
use crate::util::civil_from_days;

/// A tag, as typed: trimmed. Refused if empty or holding control
/// characters.
pub fn tag(text: &str) -> Result<String, String> {
    let tag = text.trim();
    if tag.is_empty() {
        return Err("a tag can't be empty".to_owned());
    }
    if tag.chars().any(char::is_control) {
        return Err(format!("tag {tag:?} holds control characters"));
    }
    Ok(tag.to_owned())
}

/// A field name, as typed: trimmed. Refused if empty, holding control
/// characters or `=` (which separates it from the value on the command
/// line).
pub fn field_name(text: &str) -> Result<String, String> {
    let name = text.trim();
    if name.is_empty() {
        return Err("a field needs a name".to_owned());
    }
    if name.chars().any(|c| c.is_control() || c == '=') {
        return Err(format!(
            "field name {name:?} can't hold '=' or control characters"
        ));
    }
    Ok(name.to_owned())
}

/// A field value, as typed: trimmed; empty means "no value" (clear it).
pub fn field_value(text: &str) -> Option<String> {
    let value = text.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// How precisely a date was written, coarsest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Precision {
    Year,
    Month,
    Day,
    Minute,
    Second,
}

const PRECISIONS: [Precision; 5] = [
    Precision::Year,
    Precision::Month,
    Precision::Day,
    Precision::Minute,
    Precision::Second,
];

/// A moment broken down (UTC).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Civil {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

impl Civil {
    fn from_unix(unix: i64) -> Self {
        let (year, month, day) = civil_from_days(unix.div_euclid(86_400));
        let secs = unix.rem_euclid(86_400) as u32;
        Civil {
            year,
            month,
            day,
            hour: secs / 3600,
            minute: secs % 3600 / 60,
            second: secs % 60,
        }
    }

    fn to_unix(self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400
            + i64::from(self.hour * 3600 + self.minute * 60 + self.second)
    }

    /// The start of the span of `precision` holding this moment.
    fn truncate(self, precision: Precision) -> Self {
        let mut c = self;
        if precision < Precision::Second {
            c.second = 0;
        }
        if precision < Precision::Minute {
            c.minute = 0;
            c.hour = 0;
        }
        if precision < Precision::Day {
            c.day = 1;
        }
        if precision < Precision::Month {
            c.month = 1;
        }
        c
    }

    /// The start of the span of `precision` after the one starting here.
    fn next(self, precision: Precision) -> Self {
        let mut c = self;
        match precision {
            Precision::Year => c.year += 1,
            Precision::Month if c.month == 12 => {
                c.year += 1;
                c.month = 1;
            }
            Precision::Month => c.month += 1,
            // Days, minutes and seconds have a fixed length.
            Precision::Day => return Civil::from_unix(c.to_unix() + 86_400),
            Precision::Minute => return Civil::from_unix(c.to_unix() + 60),
            Precision::Second => return Civil::from_unix(c.to_unix() + 1),
        }
        c
    }

    fn format(self, precision: Precision) -> String {
        let Civil {
            year,
            month,
            day,
            hour,
            minute,
            second,
        } = self;
        match precision {
            Precision::Year => format!("{year:04}"),
            Precision::Month => format!("{year:04}-{month:02}"),
            Precision::Day => format!("{year:04}-{month:02}-{day:02}"),
            Precision::Minute => format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}"),
            Precision::Second => {
                format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
            }
        }
    }
}

/// The date of the whole span of `precision` starting at `start`.
fn span(start: Civil, precision: Precision) -> BlobDate {
    let (from, to) = (start.to_unix(), start.next(precision).to_unix());
    let half = (to - from) / 2;
    BlobDate {
        at: from + half,
        uncertainty: half as u64,
    }
}

/// (year, month, day) to days since 1970-01-01. Howard Hinnant's algorithm.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// A number of exactly `digits` digits, within `range`.
fn number(text: &str, digits: usize, range: std::ops::RangeInclusive<u32>) -> Option<u32> {
    if text.len() != digits || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|n| range.contains(n))
}

/// Read a date as people write it (see the module docs).
pub fn parse_date(text: &str) -> Result<BlobDate, String> {
    let text = text.trim();
    if let Some((moment, give)) = text.split_once('±').or_else(|| text.split_once("+-")) {
        let uncertainty = parse_seconds(give.trim()).ok_or_else(|| {
            format!(
                "'{}' is not a duration: write it as 30s, 5min, 2h or 3d",
                give.trim()
            )
        })?;
        let date = parse_date(moment)?;
        // The moment written, rather than the middle of its span.
        return Ok(BlobDate {
            at: date.at - date.uncertainty as i64,
            uncertainty,
        });
    }
    let invalid = || {
        format!("'{text}' is not a date: write it as 2019, 2019-05, 2019-05-03 or 2019-05-03 14:30")
    };
    if let Some(unix) = text.strip_prefix('@') {
        let at = unix.trim().parse().map_err(|_| invalid())?;
        return Ok(BlobDate { at, uncertainty: 0 });
    }
    let text_utc = text.strip_suffix(['Z', 'z']).unwrap_or(text);
    let (date, time) = match text_utc.split_once(['T', 't', ' ']) {
        Some((date, time)) => (date, Some(time.trim())),
        None => (text_utc, None),
    };
    let mut parts = date.split('-');
    let mut c = Civil {
        year: 0,
        month: 1,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0,
    };
    c.year = i64::from(number(parts.next().unwrap_or(""), 4, 1..=9999).ok_or_else(invalid)?);
    let mut precision = Precision::Year;
    if let Some(month) = parts.next() {
        c.month = number(month, 2, 1..=12).ok_or_else(invalid)?;
        precision = Precision::Month;
    }
    if let Some(day) = parts.next() {
        let last = days_in_month(c.year, c.month);
        c.day = number(day, 2, 1..=last).ok_or_else(|| {
            if number(day, 2, 1..=31).is_some() {
                format!("{:04}-{:02} has no day {day}", c.year, c.month)
            } else {
                invalid()
            }
        })?;
        precision = Precision::Day;
    }
    if parts.next().is_some() {
        return Err(invalid());
    }
    if let Some(time) = time {
        if precision != Precision::Day {
            return Err(invalid());
        }
        let mut parts = time.split(':');
        c.hour = number(parts.next().unwrap_or(""), 2, 0..=23).ok_or_else(invalid)?;
        c.minute = number(parts.next().ok_or_else(invalid)?, 2, 0..=59).ok_or_else(invalid)?;
        precision = Precision::Minute;
        if let Some(second) = parts.next() {
            c.second = number(second, 2, 0..=59).ok_or_else(invalid)?;
            precision = Precision::Second;
        }
        if parts.next().is_some() {
            return Err(invalid());
        }
    }
    Ok(span(c, precision))
}

/// Write a date the way [`parse_date`] reads it: as the span it covers
/// when it is one, otherwise as the moment and how uncertain it is.
pub fn format_date(date: &BlobDate) -> String {
    let start = Civil::from_unix(date.at - date.uncertainty as i64);
    for precision in PRECISIONS {
        if start.truncate(precision) == start && span(start, precision) == *date {
            return start.format(precision);
        }
    }
    let at = Civil::from_unix(date.at).format(Precision::Second);
    match date.uncertainty {
        0 => at,
        n => format!("{at} ±{}", format_seconds(n)),
    }
}

/// A duration as [`format_seconds`] writes it (a bare number is seconds).
fn parse_seconds(text: &str) -> Option<u64> {
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (n, unit) = text.split_at(digits);
    let unit = match unit.trim() {
        "" | "s" => 1,
        "min" | "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return None,
    };
    n.parse::<u64>().ok()?.checked_mul(unit)
}

/// A duration, roughly, in its largest unit: `3d`, `5h`, `20s`.
fn format_seconds(n: u64) -> String {
    match n {
        n if n >= 86_400 => format!("{}d", n / 86_400),
        n if n >= 3600 => format!("{}h", n / 3600),
        n if n >= 60 => format!("{}min", n / 60),
        n => format!("{n}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(text: &str) -> String {
        format_date(&parse_date(text).unwrap())
    }

    #[test]
    fn dates_keep_the_precision_they_were_written_with() {
        for text in [
            "2019",
            "2019-02",
            "2020-02",
            "2019-12",
            "2019-05-03",
            "2019-05-03 14:30",
            "2019-05-03 14:30:15",
            "1969-12-31",
        ] {
            assert_eq!(round_trip(text), text);
        }
        assert_eq!(round_trip("2019-05-03T14:30Z"), "2019-05-03 14:30");
        assert_eq!(round_trip("@0"), "1970-01-01 00:00:00");
    }

    #[test]
    fn a_date_is_the_middle_of_its_span() {
        let day = parse_date("1970-01-02").unwrap();
        assert_eq!(
            day,
            BlobDate {
                at: 86_400 + 43_200,
                uncertainty: 43_200
            }
        );
        let year = parse_date("1970").unwrap();
        assert_eq!(year.uncertainty, 365 * 86_400 / 2);
        let leap = parse_date("2020-02").unwrap();
        assert_eq!(leap.uncertainty, 29 * 86_400 / 2);
        let second = parse_date("@1700000000").unwrap();
        assert_eq!(second.uncertainty, 0);
    }

    #[test]
    fn other_uncertainties_are_shown_as_such() {
        let date = BlobDate {
            at: 1_700_000_000,
            uncertainty: 7200,
        };
        assert_eq!(format_date(&date), "2023-11-14 22:13:20 ±2h");
        assert_eq!(parse_date("2023-11-14 22:13:20 ±2h").unwrap(), date);
        assert_eq!(parse_date("2023-11-14 22:13:20 +- 7200").unwrap(), date);
        let minute = parse_date("2019-05-03 14:30 ±5min").unwrap();
        assert_eq!(format_date(&minute), "2019-05-03 14:30:00 ±5min");
        assert!(parse_date("2019 ±soon").is_err());
    }

    #[test]
    fn bad_dates_are_refused() {
        for text in [
            "",
            "19",
            "2019-13",
            "2019-02-29",
            "2019-04-31",
            "2019-5-3",
            "2019-05 14:30",
            "2019-05-03 25:00",
            "2019-05-03 14",
            "2019-05-03-01",
            "yesterday",
            "@x",
        ] {
            assert!(parse_date(text).is_err(), "{text:?} was accepted");
        }
        assert!(parse_date("2020-02-29").is_ok());
        assert!(parse_date("2019-02-29").unwrap_err().contains("has no day"));
    }

    #[test]
    fn tags_and_field_names_are_trimmed_and_checked() {
        assert_eq!(tag("  holiday ").unwrap(), "holiday");
        assert!(tag("  ").is_err());
        assert!(tag("a\nb").is_err());
        assert_eq!(field_name(" camera ").unwrap(), "camera");
        assert!(field_name("a=b").is_err());
        assert_eq!(field_value("  "), None);
        assert_eq!(field_value(" x ").as_deref(), Some("x"));
    }
}
