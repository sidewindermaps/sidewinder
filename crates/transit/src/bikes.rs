//! Modes, what riders take, and whether a ride takes a bike: the feed's
//! `bikes_allowed`, or the agency's rules from the ledger where it doesn't say.

use crate::ledger::BikeRule;
use anyhow::{Result, bail};
use chrono::{Datelike, NaiveDateTime, Timelike};

pub const TRAM: u8 = 0;
pub const METRO: u8 = 1;
pub const RAIL: u8 = 2;
pub const BUS: u8 = 3;
pub const FERRY: u8 = 4;
pub const CABLE_TRAM: u8 = 5;
pub const AERIAL: u8 = 6;
pub const FUNICULAR: u8 = 7;
pub const MONORAIL: u8 = 8;
/// Coaches, long-distance and high-speed trains, flights, taxis, booked
/// buses: what a client leaves out.
pub const OUT: u8 = 15;

pub const MODE_NAMES: [&str; 9] = ["tram", "metro", "rail", "bus", "ferry", "cable", "aerial", "funicular", "monorail"];

/// A GTFS route type, basic or extended, as a mode.
pub fn mode(rtype: u16) -> u8 {
    match rtype {
        0 | 900..=999 => TRAM,
        1 | 400..=404 => METRO,
        405 | 12 => MONORAIL,
        101 | 102 | 105 => OUT,
        2 | 100..=199 => RAIL,
        715 => OUT,
        3 | 11 | 700..=799 | 800..=899 => BUS,
        4 | 1000..=1099 | 1200..=1299 => FERRY,
        5 => CABLE_TRAM,
        6 | 1300..=1399 => AERIAL,
        7 | 1400..=1499 => FUNICULAR,
        _ => OUT,
    }
}

/// What riders take: 0 a train, 1 a bus, 2 a ferry, 3 what comes with either
/// (funiculars, cable cars), 4 nothing (left out).
pub fn take_kind(mode: u8) -> u8 {
    match mode {
        BUS => 1,
        FERRY => 2,
        AERIAL | FUNICULAR => 3,
        OUT => 4,
        _ => 0,
    }
}

/// A client's kind on screen: train, bus or ferry.
pub fn shown(mode: u8) -> &'static str {
    match mode {
        BUS => "bus",
        FERRY => "ferry",
        _ => "train",
    }
}

pub const UNKNOWN: u8 = 0;
pub const YES: u8 = 1;
pub const NO: u8 = 2;
/// The ledger's rules decide, by the ride's day and time.
pub const RULES: u8 = 3;

fn value(s: &str) -> u8 {
    match s {
        "yes" => YES,
        "no" => NO,
        _ => UNKNOWN,
    }
}

pub fn word(v: u8) -> &'static str {
    match v {
        YES => "yes",
        NO => "no",
        _ => "unknown",
    }
}

#[derive(Clone, Debug)]
pub struct Rule {
    modes: u32,
    agencies: Vec<String>,
    /// Bit 0 Monday .. bit 6 Sunday.
    days: u8,
    /// Minutes after local midnight, [from, to).
    times: Vec<(u32, u32)>,
    months: u16,
    pub bikes: u8,
}

fn day(s: &str) -> Result<u32> {
    Ok(match s.trim() {
        "Mo" => 0,
        "Tu" => 1,
        "We" => 2,
        "Th" => 3,
        "Fr" => 4,
        "Sa" => 5,
        "Su" => 6,
        other => bail!("{other:?} isn't a day (Mo..Su)"),
    })
}

fn minutes(s: &str) -> Result<u32> {
    let (h, m) = s.trim().split_once(':').ok_or_else(|| anyhow::anyhow!("{s:?} isn't HH:MM"))?;
    let (h, m): (u32, u32) = (h.parse()?, m.parse()?);
    if h > 24 || m > 59 {
        bail!("{s:?} isn't a time of day");
    }
    Ok(h * 60 + m)
}

impl Rule {
    pub fn compile(r: &BikeRule) -> Result<Rule> {
        let mut modes = 0u32;
        for m in &r.modes {
            let Some(i) = MODE_NAMES.iter().position(|n| n == m) else {
                bail!("{m:?} isn't a mode ({MODE_NAMES:?})")
            };
            modes |= 1 << i;
        }
        let mut days = 0u8;
        for part in r.days.split(',').filter(|p| !p.trim().is_empty()) {
            match part.split_once('-') {
                Some((a, b)) => {
                    let (a, b) = (day(a)?, day(b)?);
                    let mut d = a;
                    loop {
                        days |= 1 << d;
                        if d == b {
                            break;
                        }
                        d = (d + 1) % 7;
                    }
                }
                None => days |= 1 << day(part)?,
            }
        }
        let mut times = Vec::new();
        for t in &r.times {
            let (a, b) = t.split_once('-').ok_or_else(|| anyhow::anyhow!("{t:?} isn't HH:MM-HH:MM"))?;
            times.push((minutes(a)?, minutes(b)?));
        }
        let mut months = 0u16;
        for &m in &r.months {
            if !(1..=12).contains(&m) {
                bail!("{m} isn't a month");
            }
            months |= 1 << (m - 1);
        }
        Ok(Rule {
            modes: if modes == 0 { u32::MAX } else { modes },
            agencies: r.agencies.clone(),
            days: if days == 0 { 0x7f } else { days },
            times,
            months: if months == 0 { 0xfff } else { months },
            bikes: value(&r.bikes),
        })
    }

    /// Whether the rule speaks for this line at all (its mode and agency).
    pub fn covers(&self, mode: u8, agency: &str) -> bool {
        self.modes & (1 << mode) != 0 && (self.agencies.is_empty() || self.agencies.iter().any(|a| a == agency))
    }

    /// Whether it applies at this local time.
    pub fn at(&self, local: NaiveDateTime) -> bool {
        let d = local.weekday().num_days_from_monday();
        let m = local.hour() * 60 + local.minute();
        self.days & (1 << d) != 0
            && self.months & (1 << (local.month() - 1)) != 0
            && (self.times.is_empty() || self.times.iter().any(|&(a, b)| m >= a && m < b))
    }

    /// Local minutes at which this rule can change, including a new day.
    pub fn boundaries(&self) -> impl Iterator<Item = u32> + '_ {
        std::iter::once(0).chain(self.times.iter().flat_map(|&(a, b)| [a, b]))
    }

    /// Whether the rule's answer depends on when.
    pub fn timed(&self) -> bool {
        !self.times.is_empty() || self.days != 0x7f || self.months != 0xfff
    }
}

/// A feed's rules, compiled.
#[derive(Clone, Debug, Default)]
pub struct FeedRules {
    pub default: u8,
    pub rules: Vec<Rule>,
}

impl FeedRules {
    pub fn compile(b: &crate::ledger::Bikes) -> Result<FeedRules> {
        Ok(FeedRules {
            default: value(&b.default),
            rules: b.rules.iter().map(Rule::compile).collect::<Result<_>>()?,
        })
    }

    /// For a line whose trips don't say: YES, NO or UNKNOWN whatever the time,
    /// or RULES when the answer depends on the day and time.
    pub fn static_answer(&self, mode: u8, agency: &str) -> u8 {
        match self.rules.iter().find(|r| r.covers(mode, agency)) {
            Some(r) if r.timed() => RULES,
            Some(r) => r.bikes,
            None => self.default,
        }
    }

    /// The first rule that speaks for this line now, if any.
    pub fn rule_at(&self, mode: u8, agency: &str, local: NaiveDateTime) -> Option<u8> {
        self.rules.iter().find(|r| r.covers(mode, agency) && r.at(local)).map(|r| r.bikes)
    }

    /// The first rule that speaks for this line, if none of its rules depend on when.
    pub fn rule_static(&self, mode: u8, agency: &str) -> Option<u8> {
        self.rules.iter().find(|r| r.covers(mode, agency)).filter(|r| !r.timed()).map(|r| r.bikes)
    }

    /// At this local time.
    pub fn answer(&self, mode: u8, agency: &str, local: NaiveDateTime) -> u8 {
        self.rules
            .iter()
            .find(|r| r.covers(mode, agency) && r.at(local))
            .map_or(self.default, |r| r.bikes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(modes: &[&str], days: &str, times: &[&str], bikes: &str) -> BikeRule {
        BikeRule {
            modes: modes.iter().map(|s| s.to_string()).collect(),
            agencies: Vec::new(),
            days: days.into(),
            times: times.iter().map(|s| s.to_string()).collect(),
            months: Vec::new(),
            bikes: bikes.into(),
            why: String::new(),
        }
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn rush_hours_keep_bikes_off_trains_and_the_first_rule_decides() {
        let rules = FeedRules {
            default: YES,
            rules: vec![
                Rule::compile(&rule(&["metro"], "Mo-Fr", &["07:00-09:00", "16:00-18:00"], "no")).unwrap(),
                Rule::compile(&rule(&["bus"], "", &[], "no")).unwrap(),
            ],
        };
        // Wednesday 4 November 2026.
        assert_eq!(rules.answer(METRO, "", at("2026-11-04 08:15")), NO);
        assert_eq!(rules.answer(METRO, "", at("2026-11-04 09:00")), YES);
        assert_eq!(rules.answer(METRO, "", at("2026-11-07 08:15")), YES, "Saturday");
        assert_eq!(rules.answer(BUS, "", at("2026-11-07 08:15")), NO);
        assert_eq!(rules.static_answer(METRO, ""), RULES);
        assert_eq!(rules.static_answer(BUS, ""), NO);
        assert_eq!(rules.static_answer(RAIL, ""), YES);
    }

    #[test]
    fn day_ranges_wrap_and_bad_rules_are_refused() {
        let r = Rule::compile(&rule(&[], "Sa-Mo", &[], "no")).unwrap();
        assert!(r.at(at("2026-11-08 12:00")), "Sunday");
        assert!(r.at(at("2026-11-09 12:00")), "Monday");
        assert!(!r.at(at("2026-11-10 12:00")), "Tuesday");
        assert!(Rule::compile(&rule(&["boat"], "", &[], "no")).is_err());
        assert!(Rule::compile(&rule(&[], "Xx", &[], "no")).is_err());
        assert!(Rule::compile(&rule(&[], "", &["7-9"], "no")).is_err());
    }

    #[test]
    fn route_types_basic_and_extended() {
        assert_eq!(mode(0), TRAM);
        assert_eq!(mode(1), METRO);
        assert_eq!(mode(2), RAIL);
        assert_eq!(mode(3), BUS);
        assert_eq!(mode(4), FERRY);
        assert_eq!(mode(109), RAIL);
        assert_eq!(mode(101), OUT, "high-speed trains are booked ahead");
        assert_eq!(mode(200), OUT, "coaches");
        assert_eq!(mode(401), METRO);
        assert_eq!(mode(715), OUT, "demand-responsive");
        assert_eq!(mode(1200), FERRY);
        assert_eq!(take_kind(FUNICULAR), 3);
    }
}
