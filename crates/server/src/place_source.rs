//! What a route reads of places: the places along its line, for `passPlaces`,
//! and a place's outline, for a pass-by point's `place`. Routing stays the
//! engine's; where the places come from is a `PlaceSource`'s.

use serde_json::Value;
use sidewinder_core::outline::Polygons;

/// Where a route's places come from.
pub trait PlaceSource: Send + Sync + 'static {
    /// The places along `line` that `ask` asks for, from the one snapshot
    /// that covers the line's start, read in one call. Err("unavailable")
    /// when nothing is loaded at all (no stamp); Ok(None) when nothing
    /// covers the start.
    fn along(&self, line: &[[f64; 2]], ask: &AlongAsk) -> Result<Option<Along>, &'static str>;
    /// A place's point and outline by id, near `near`: None for an unknown
    /// or closed place, one without an outline, or a source it couldn't read.
    fn outline(&self, near: [f64; 2], id: &str) -> Option<([f64; 2], Polygons)>;
}

/// Which places an endpoint picks: any of `tags` (a category takes in everything under it), none of
/// `exclude_tags`, and every minimum given, a place without that score
/// failing it. The same object on every endpoint that picks places.
#[derive(serde::Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaceFilter {
    /// Any of these; empty: any place.
    #[serde(default)]
    pub tags: Vec<String>,
    /// None of these; empty by default on every endpoint.
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    pub min_quality: Option<f64>,
    pub min_prominence: Option<f64>,
    pub min_sightseeing: Option<f64>,
    pub min_offbeat: Option<f64>,
}

/// The signal tags: what a place is like, beside what it is. Every source
/// knows them, whether or not a place has one.
pub const SIGNALS: [&str; 4] = ["chain", "heritage", "offbeat", "sight"];

/// A filter's lists: at most this many tags each.
pub const MAX_FILTER_TAGS: usize = 64;
/// A tag: at most this many characters.
pub const MAX_TAG_CHARS: usize = 100;

impl PlaceFilter {
    /// `passPlaces`' filter when it's sent none: sights and offbeat places.
    pub fn worth_seeing() -> PlaceFilter {
        PlaceFilter {
            tags: vec!["sight".into(), "offbeat".into()],
            ..PlaceFilter::default()
        }
    }

    /// Whether it takes every place: no tags, no exclusions, no minimums.
    pub fn is_empty(&self) -> bool {
        *self == PlaceFilter::default()
    }

    /// What's wrong with it, as a client reads it (`field`: its name in the
    /// request), or None.
    pub fn problem(&self, field: &str) -> Option<String> {
        for (name, list) in [("tags", &self.tags), ("excludeTags", &self.exclude_tags)] {
            if list.len() > MAX_FILTER_TAGS || list.iter().any(|t| t.is_empty() || t.chars().count() > MAX_TAG_CHARS) {
                return Some(format!("{field}.{name} is up to {MAX_FILTER_TAGS} tags of 1 to {MAX_TAG_CHARS} characters."));
            }
        }
        for (name, min) in [
            ("minQuality", self.min_quality),
            ("minSightseeing", self.min_sightseeing),
            ("minOffbeat", self.min_offbeat),
        ] {
            if min.is_some_and(|x| !(x.is_finite() && (0.0..=10.0).contains(&x))) {
                return Some(format!("{field}.{name} is a number from 0 to 10."));
            }
        }
        if self.min_prominence.is_some_and(|x| !(x.is_finite() && x >= 0.0)) {
            return Some(format!("{field}.minProminence is a number of 0 or more."));
        }
        None
    }

    /// Whether the scores pass every minimum: a missing score fails one.
    pub fn scores_pass(&self, s: &Scores) -> bool {
        let at_least = |min: Option<f64>, v: Option<f64>| min.is_none_or(|m| v.is_some_and(|v| v >= m));
        at_least(self.min_quality, s.quality)
            && at_least(self.min_prominence, s.prominence)
            && at_least(self.min_sightseeing, s.sightseeing)
            && at_least(self.min_offbeat, s.offbeat)
    }

    /// Whether a place whose tags `has` answers passes the lists: any of
    /// `tags`, none of `exclude_tags`. A place's tags hold its categories'
    /// ancestors, so `has` is a plain membership test.
    pub fn tags_pass(&self, has: impl Fn(&str) -> bool) -> bool {
        (self.tags.is_empty() || self.tags.iter().any(|t| has(t))) && !self.exclude_tags.iter().any(|t| has(t))
    }
}

/// A place's four scores, each None where it has none.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scores {
    pub quality: Option<f64>,
    pub prominence: Option<f64>,
    pub sightseeing: Option<f64>,
    pub offbeat: Option<f64>,
}

impl Scores {
    /// What a place is worth passing: the highest of its sightseeing,
    /// offbeat and quality; None when it has none of them.
    pub fn worth(&self) -> Option<f64> {
        [self.sightseeing, self.offbeat, self.quality].into_iter().flatten().reduce(f64::max)
    }
}

/// How a place source handles opening-hours matching when `openAt` is set.
#[derive(serde::Deserialize, serde::Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum OpenFilter {
    /// Require the place to have known opening hours and be open at `openAt`.
    Open,
    /// Include places known to be open or whose opening hours are unknown (default).
    #[default]
    OpenOrUnknown,
}

/// Validates an `openAt` local wall-clock timestamp: strictly `YYYY-MM-DDTHH:MM`
/// or `YYYY-MM-DDTHH:MM:SS` with no UTC offset (`Z`, `+HH:MM`, `-HH:MM`),
/// fractional seconds, or whitespace.
pub fn validate_open_at(raw: &str) -> Result<(), String> {
    const MSG: &str = "openAt must be a local wall-clock timestamp YYYY-MM-DDTHH:MM or YYYY-MM-DDTHH:MM:SS without a timezone offset or Z.";
    let bytes = raw.as_bytes();
    if bytes.len() != 16 && bytes.len() != 19 {
        return Err(MSG.to_string());
    }
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' || bytes[13] != b':' || (bytes.len() == 19 && bytes[16] != b':') {
        return Err(MSG.to_string());
    }
    let digit_positions: &[usize] = if bytes.len() == 16 {
        &[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15]
    } else {
        &[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18]
    };
    if !digit_positions.iter().all(|&i| bytes[i].is_ascii_digit()) {
        return Err(MSG.to_string());
    }
    let y: i32 = raw[0..4].parse().map_err(|_| MSG.to_string())?;
    let m: u32 = raw[5..7].parse().map_err(|_| MSG.to_string())?;
    let d: u32 = raw[8..10].parse().map_err(|_| MSG.to_string())?;
    let h: u32 = raw[11..13].parse().map_err(|_| MSG.to_string())?;
    let min: u32 = raw[14..16].parse().map_err(|_| MSG.to_string())?;
    let sec: u32 = if bytes.len() == 19 {
        raw[17..19].parse().map_err(|_| MSG.to_string())?
    } else {
        0
    };
    if chrono::NaiveDate::from_ymd_opt(y, m, d).is_none() || chrono::NaiveTime::from_hms_opt(h, min, sec).is_none() {
        return Err(MSG.to_string());
    }
    Ok(())
}

/// What a route asks of the places along its line.
#[derive(Clone, Copy)]
pub struct AlongAsk<'a> {
    /// Metres either side of the line.
    pub corridor: f64,
    /// At most this many places.
    pub limit: usize,
    /// Which places. An empty filter takes every place in the corridor (a
    /// turn's corner landmark).
    pub filter: &'a PlaceFilter,
    /// Place ids left out.
    pub exclude: &'a [String],
    /// When set, return only places whose id is in this list (still subject
    /// to the corridor, the filter and exclude). A source should return
    /// every matching id in the corridor whatever its usual cap (`limit`).
    pub only: Option<&'a [String]>,
    /// Optional local wall-clock timestamp (`YYYY-MM-DDTHH:MM` or
    /// `YYYY-MM-DDTHH:MM:SS`) for filtering places by opening hours.
    pub open_at: Option<&'a str>,
    /// Opening-hours filter mode when `open_at` is set (`Open` or `OpenOrUnknown`).
    pub open_filter: Option<OpenFilter>,
}

/// The places along a line, from one snapshot.
pub struct Along {
    /// `meta.places`' entry ({region, builtAt}) of the snapshot chosen,
    /// present even when reading it failed.
    pub stamp: Value,
    /// The places, or "busy" (past the source's deadline) or "unavailable"
    /// (the snapshot couldn't be read): `passPlaces.error`.
    pub found: Result<Found, &'static str>,
}

/// The places found, in the source's order.
pub struct Found {
    pub places: Vec<Passable>,
    /// The filter's tags the source doesn't know.
    pub unknown: Vec<String>,
    /// The credits for a union of places' `sources`, in the source's order.
    pub credits: Box<dyn Fn(u64) -> Vec<Value> + Send + Sync>,
}

/// A place a route may pass.
pub struct Passable {
    /// As `/v1/places/along` answers it.
    pub row: Value,
    pub id: String,
    pub name: String,
    pub point: [f64; 2],
    pub scores: Scores,
    pub outline: Option<Polygons>,
    /// The source's own bits, for `Found::credits`.
    pub sources: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filter_reads_and_checks() {
        let f: PlaceFilter = serde_json::from_value(serde_json::json!({"tags": ["cafe"], "excludeTags": ["chain"], "minQuality": 5})).unwrap();
        assert_eq!(f.tags, ["cafe"]);
        assert_eq!(f.min_quality, Some(5.0));
        assert!(f.problem("filter").is_none());
        assert!(serde_json::from_value::<PlaceFilter>(serde_json::json!({"interests": ["coffee"]})).is_err());
        let bad = PlaceFilter {
            min_sightseeing: Some(11.0),
            ..PlaceFilter::default()
        };
        assert_eq!(bad.problem("filter").as_deref(), Some("filter.minSightseeing is a number from 0 to 10."));
        assert!(PlaceFilter::default().is_empty() && !PlaceFilter::worth_seeing().is_empty());
    }

    #[test]
    fn tags_any_exclusions_none_minimums_all() {
        let f = PlaceFilter {
            tags: vec!["food_and_drink".into(), "sight".into()],
            exclude_tags: vec!["chain".into()],
            min_quality: Some(5.0),
            ..PlaceFilter::default()
        };
        let has = |tags: &'static [&'static str]| move |t: &str| tags.contains(&t);
        assert!(f.tags_pass(has(&["cafe", "food_and_drink"])));
        assert!(!f.tags_pass(has(&["cafe", "food_and_drink", "chain"])));
        assert!(!f.tags_pass(has(&["dentist"])));
        let q = |quality| Scores { quality, ..Scores::default() };
        assert!(f.scores_pass(&q(Some(5.0))) && !f.scores_pass(&q(Some(4.9))) && !f.scores_pass(&q(None)));
        assert!(PlaceFilter::default().tags_pass(has(&[])));
    }

    #[test]
    fn worth_is_the_highest_score() {
        let s = Scores {
            quality: Some(6.0),
            sightseeing: Some(4.0),
            offbeat: Some(8.0),
            prominence: Some(90.0),
        };
        assert_eq!(s.worth(), Some(8.0), "prominence isn't on the same scale");
        assert_eq!(Scores::default().worth(), None);
    }

    #[test]
    fn validate_open_at_accepts_local_wall_clock_and_rejects_offsets_and_invalid_dates() {
        assert!(validate_open_at("2026-06-15T19:30").is_ok());
        assert!(validate_open_at("2026-06-15T19:30:45").is_ok());
        assert!(validate_open_at("2024-02-29T00:00:00").is_ok());
        assert!(validate_open_at("2026-12-31T23:59:59").is_ok());

        for bad in [
            "2026-06-15T19:30Z",
            "2026-06-15T19:30:00Z",
            "2026-06-15T19:30:00+00:00",
            "2026-06-15T19:30:00-05:00",
            "2026-06-15t19:30",
            "2026-06-15 19:30",
            "2026-06-15",
            "2026-02-29T12:00",
            "2026-02-30T12:00",
            "2026-13-01T12:00",
            "2026-06-15T24:00",
            "2026-06-15T19:60",
            "2026-06-15T19:30:60",
            "2026-06-15T19:30.000",
            " 2026-06-15T19:30",
            "",
        ] {
            assert!(validate_open_at(bad).is_err(), "should reject {bad:?}");
        }
    }
}
