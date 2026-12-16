//! Whole-day access at the graph's build date. Clock times and weekdays wait
//! for a departure-time API; importing on a Monday must not close a week.

use crate::tags::Tags;
use anyhow::{Result, bail};
use std::fmt;

pub const KEYS: [&str; 4] = ["access:conditional", "vehicle:conditional", "bicycle:conditional", "foot:conditional"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    year: u16,
    month: u8,
    day: u8,
}

impl Date {
    pub fn parse(s: &str) -> Result<Self> {
        let mut p = s.split('-');
        if let (Some(y), Some(m), Some(d), None) = (p.next(), p.next(), p.next(), p.next())
            && y.len() == 4
            && m.len() == 2
            && d.len() == 2
            && let (Ok(y), Ok(m), Ok(d)) = (y.parse(), m.parse(), d.parse())
            && let Some(date) = Self::new(y, m, d)
        {
            return Ok(date);
        }
        bail!("expected a valid date YYYY-MM-DD, got {s:?}")
    }

    fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        (year > 0 && day > 0 && day <= days(year, month)).then_some(Self { year, month, day })
    }

    pub fn from_unix(seconds: u64) -> Result<Self> {
        Self::parse(&sidewinder_core::graph::iso8601(i64::try_from(seconds)?)[..10])
    }

    pub fn today() -> Self {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is before Unix epoch")
            .as_secs();
        Self::from_unix(secs).expect("current Unix timestamp produces a valid ISO date")
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

fn days(year: u16, month: u8) -> u8 {
    match month {
        2 => {
            if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    }
}

fn month(s: &str) -> Option<u8> {
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|m| *m == s)
        .map(|i| i as u8 + 1)
}

// A yearless endpoint uses a leap year, so Feb 29 is still a valid season boundary.
fn endpoint(s: &str, end: bool) -> Option<(Date, bool)> {
    if let Ok(date) = Date::parse(s) {
        return Some((date, false));
    }
    let mut p = s.split_whitespace();
    let (year, mon, day, yearless) = match (p.next(), p.next(), p.next(), p.next()) {
        (Some(m), None, None, None) => (2000, month(m)?, None, true),
        (Some(m), Some(d), None, None) if month(m).is_some() => (2000, month(m)?, Some(d.parse().ok()?), true),
        (Some(y), Some(m), None, None) if y.len() == 4 => (y.parse().ok()?, month(m)?, None, false),
        (Some(y), Some(m), Some(d), None) if y.len() == 4 => (y.parse().ok()?, month(m)?, Some(d.parse().ok()?), false),
        _ => return None,
    };
    Some((Date::new(year, mon, day.unwrap_or(if end { days(year, mon) } else { 1 }))?, yearless))
}

fn range(s: &str, date: Date) -> Option<bool> {
    let (a, b) = if let Some(pair) = s.split_once(" to ") {
        pair
    } else if s.len() == 21 && Date::parse(s.get(..10)?).is_ok() && s.get(10..11)? == "-" {
        (s.get(..10)?, s.get(11..)?)
    } else if Date::parse(s).is_ok() {
        (s, s)
    } else {
        s.split_once('-').unwrap_or((s, s))
    };
    let ((a, ay), (b, by)) = (endpoint(a.trim(), false)?, endpoint(b.trim(), true)?);
    if ay != by {
        return None;
    }
    if ay {
        let (a, b, d) = ((a.month, a.day), (b.month, b.day), (date.month, date.day));
        Some(if a <= b { a <= d && d <= b } else { d >= a || d <= b })
    } else {
        (a <= b).then_some(a <= date && date <= b)
    }
}

/// Some(active) only when the entire condition is a supported date or union
/// of dates. A date followed by clock times is not a whole-day closure.
pub fn condition(s: &str, date: Date) -> Option<bool> {
    let s = s.trim();
    let s = if s.starts_with('(') {
        s.strip_prefix('(')?.strip_suffix(')')?.trim()
    } else {
        s
    };
    let mut active = false;
    for part in s.split(';') {
        active |= range(part.trim(), date)?;
    }
    Some(active)
}

/// An active conditional overrides the same key's ordinary value. A more
/// specific ordinary permission still beats a general conditional closure.
pub fn override_for(w: &(impl Tags + ?Sized), date: Date, foot: bool) -> Option<&str> {
    let keys: &[(&str, &str)] = if foot {
        &[("foot", "foot:conditional"), ("access", "access:conditional")]
    } else {
        &[
            ("bicycle", "bicycle:conditional"),
            ("vehicle", "vehicle:conditional"),
            ("access", "access:conditional"),
        ]
    };
    for &(plain, conditional) in keys {
        if let Some(raw) = w.tag(conditional)
            && let Some((value, cond)) = raw.split_once('@')
            && condition(cond, date) == Some(true)
            && matches!(
                value.trim(),
                "no" | "yes"
                    | "private"
                    | "restricted"
                    | "military"
                    | "emergency"
                    | "permit"
                    | "agricultural"
                    | "forestry"
                    | "delivery"
                    | "designated"
                    | "official"
                    | "permissive"
                    | "dismount"
            )
        {
            return Some(value.trim());
        }
        if w.tag(plain).is_some() {
            return None;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_days_and_seasons_have_inclusive_ends() {
        let day = Date::parse("2026-10-14").unwrap();
        for s in [
            "2026 Oct 01-2026 Dec 15",
            "Oct-Jun",
            "2026 Oct",
            "Oct 14",
            "(2025 Oct - 2026 Jan 31; 2026 Sep 01 - 2026 Oct 15)",
            "2026-10-01 to 2026-12-15",
            "2026-10-01-2026-12-15",
        ] {
            assert_eq!(condition(s, day), Some(true), "{s}");
        }
        for s in ["Nov-May", "Nov 15-Apr 30", "Jan 1 - Apr 14", "2026 Jun 01-2026 Sep 01"] {
            assert_eq!(condition(s, day), Some(false), "{s}");
        }
        for d in ["2026-10-01", "2026-12-15"] {
            assert_eq!(condition("2026 Oct 01-2026 Dec 15", Date::parse(d).unwrap()), Some(true));
        }
        assert_eq!(condition("Feb", Date::parse("2024-02-29").unwrap()), Some(true));
        assert!(Date::parse("2026-02-29").is_err());
    }

    #[test]
    fn never_turn_a_partial_day_or_bad_date_into_a_closure() {
        let day = Date::parse("2026-10-14").unwrap();
        for s in [
            "Mo-Fr",
            "Mo-Fr 07:00-09:00",
            "2026 Oct 14 07:00-09:00",
            "Oct-Jun Mo-Fr",
            "Oct; PH",
            "Oct;",
            "Oct 32",
            "2026 Feb 29",
            "2026 Dec-2026 Jan",
            "2026 Oct-Mar",
            "wet",
            "sunset-sunrise",
            "Oct) junk",
            "(Oct",
            "18 May-31 Oct",
        ] {
            assert_eq!(condition(s, day), None, "{s}");
        }
    }
}
