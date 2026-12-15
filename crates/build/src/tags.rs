// Bike and foot access, priorities, speeds and tag parsing:
// Ported from GraphHopper 11.1 (https://github.com/graphhopper/graphhopper/tree/11.1),
// Copyright 2012 - 2024 GraphHopper GmbH, under the Apache License, Version 2.0.
// Modified for Sidewinder: Rust graph/types, local models and subsequent fixes.
// See NOTICE and LICENSES/Apache-2.0.txt; this is not an unchanged upstream file.

//! What a way's tags mean for routing.
//!
//! Two sets of rules live here:
//! - GraphHopper's bike profile (access, oneways, priority, speed), ported
//!   from its 11.1 source (BikeCommonAccessParser, BikeCommonPriorityParser,
//!   BikeCommonAverageSpeedParser). Its quirks are kept on purpose: a
//!   street with no posted speed has no speed (not 0, not 50).
//! - Street classification facts: how busy a street is (`traffic_level`) and
//!   what bike infrastructure it has (`bike_infra_directions`).
//!
//! `way_info` gathers both into what the graph keeps per way.

use sidewinder_core::graph::{
    FOOT_BWD, FOOT_FWD, NO_WIDTH, W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_BRIDGE, W_FERRY, W_FOOT, W_ROUNDABOUT, W_TUNNEL, W2_AREA, W2_CROSSING, W2_CROSSING_MARKED,
    W2_CROSSING_SIGNALS, W2_CROSSING_UNMARKED, W2_LIT, W2_SIDEWALK, W3_ALLEY, W3_CLOSED, W3_FOOTWAY, W3_LEFT_HAND, W3_PEDESTRIAN, W3_PRIVATE, W3_WRONG_BWD,
    W3_WRONG_FWD, WayInfo,
};
pub use sidewinder_core::kinds::{
    BUSY, INFRA_BY_DIRECTION, INFRA_NAMES, INFRA_NONE, INFRA_PAINT, INFRA_PATH, INFRA_PROTECTED, INFRA_SHARROW, INFRA_TRACK_HELD, MODERATE, QUIET, RoadClass,
    is_rough, traffic_level,
};

/// A way's tags, by key: borrowed from the file as it's read, or a
/// `RawWay`'s own copies.
pub trait Tags {
    /// The value of `k`, if the way has it.
    fn tag(&self, k: &str) -> Option<&str>;
    /// Every key and value, for the rules that look for a pattern of keys.
    fn each(&self, f: &mut dyn FnMut(&str, &str));
    /// Whether the way's country drives on the left (`Rules`). A wrapper
    /// passes on what it wraps.
    fn drives_on_left(&self) -> bool {
        false
    }
    /// How an undirected lone track on a one-way street carries bikes.
    fn one_way_tracks(&self) -> TrackHabit {
        TrackHabit::BySide
    }
}

impl Tags for [(&str, &str)] {
    fn tag(&self, k: &str) -> Option<&str> {
        self.iter().find(|(kk, _)| *kk == k).map(|(_, v)| *v)
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        for (k, v) in self {
            f(k, v);
        }
    }
}

// ---------------------------------------------------------------- small helpers
fn has(w: &(impl Tags + ?Sized), k: &str, values: &[&str]) -> bool {
    w.tag(k).is_some_and(|v| values.contains(&v))
}
fn is(w: &(impl Tags + ?Sized), k: &str, v: &str) -> bool {
    w.tag(k) == Some(v)
}

const INTENDED: &[&str] = &["yes", "designated", "official", "permissive"];
const ONEWAYS: &[&str] = &["yes", "true", "1", "-1"];
/// What closes a way to bikes (GraphHopper's restricted values for bikes; private is blocked).
const BIKE_RESTRICTED: &[&str] = &[
    "no",
    "restricted",
    "military",
    "emergency",
    "private",
    "permit",
    "agricultural",
    "forestry",
    "delivery",
];
/// What closes a way to walkers.
const FOOT_RESTRICTED: &[&str] = &["no", "restricted", "military", "emergency", "private", "permit"];

/// A speed tag in km/h: "25 mph", "50", "none". GraphHopper's semantics: "none"
/// only counts on motorways, trunks and primaries; anything over 150 is 150.
pub fn parse_speed(v: &str, highway: &str) -> Option<f32> {
    let v = v.split(';').next().unwrap_or("").trim();
    if v.eq_ignore_ascii_case("none") {
        return matches!(highway, "motorway" | "motorway_link" | "trunk" | "trunk_link" | "primary").then_some(150.0);
    }
    if v.eq_ignore_ascii_case("walk") {
        return Some(6.0);
    }
    let num_len = v.bytes().take_while(|b| b.is_ascii_digit() || *b == b'.').count();
    let n: f32 = v[..num_len].parse().ok()?;
    if !n.is_finite() {
        return None;
    }
    let rest = v[num_len..].trim();
    let starts_ci = |prefix: &str| rest.get(..prefix.len()).is_some_and(|s| s.eq_ignore_ascii_case(prefix));
    let kmh = if starts_ci("mph") {
        n * 1.609344
    } else if starts_ci("knots") {
        n * 1.852
    } else if rest.is_empty() || starts_ci("km") {
        n
    } else {
        return None;
    };
    (kmh.is_finite() && kmh > 0.0).then_some(kmh.min(150.0))
}

/// The posted speed one way along the way (GraphHopper's parseMaxSpeed), and
/// a national default named by its code (`DE:urban`, `GB:nsl_single`) in
/// `maxspeed`, or, where that says nothing, in `maxspeed:type`,
/// `source:maxspeed` or `zone:maxspeed`. Posted numeric limits take
/// precedence over named defaults. A way with no speed at all stays unknown.
pub fn maxspeed(w: &(impl Tags + ?Sized), backward: bool) -> Option<f32> {
    let hw = w.tag("highway").unwrap_or("");
    let direction = if backward { "maxspeed:backward" } else { "maxspeed:forward" };
    let numeric = |k: &str| w.tag(k).and_then(|v| parse_speed(v, hw));
    let named = |k: &str| w.tag(k).and_then(|v| default_speed(v, w, backward));
    numeric(direction)
        .or_else(|| numeric("maxspeed"))
        .or_else(|| named(direction))
        .or_else(|| named("maxspeed"))
        .or_else(|| ["maxspeed:type", "source:maxspeed", "zone:maxspeed"].iter().find_map(|k| named(k)))
}

/// Basic statutory national/regional road default speed limits used to resolve
/// named OSM speed codes (`DE:urban`, `GB:nsl_single`, `US:rural`, etc.).
#[derive(Clone, Copy)]
struct StatutorySpeeds {
    code: &'static str,
    mph: bool,
    urban: Option<&'static str>,
    rural: Option<&'static str>,
    dual: Option<&'static str>,
    motorroad: Option<&'static str>,
    motorway: Option<&'static str>,
    living_street: Option<&'static str>,
    pedestrian: Option<&'static str>,
    bicycle_road: Option<&'static str>,
    school: Option<&'static str>,
}

impl StatutorySpeeds {
    const fn kmh(
        code: &'static str,
        urban: Option<&'static str>,
        rural: Option<&'static str>,
        dual: Option<&'static str>,
        motorroad: Option<&'static str>,
        motorway: Option<&'static str>,
    ) -> Self {
        Self {
            code,
            mph: false,
            urban,
            rural,
            dual,
            motorroad,
            motorway,
            living_street: None,
            pedestrian: None,
            bicycle_road: None,
            school: None,
        }
    }

    const fn mph(
        code: &'static str,
        urban: Option<&'static str>,
        rural: Option<&'static str>,
        dual: Option<&'static str>,
        motorway: Option<&'static str>,
    ) -> Self {
        Self {
            code,
            mph: true,
            urban,
            rural,
            dual,
            motorroad: None,
            motorway,
            living_street: None,
            pedestrian: None,
            bicycle_road: None,
            school: None,
        }
    }

    const fn with_streets(
        mut self,
        living_street: Option<&'static str>,
        pedestrian: Option<&'static str>,
        bicycle_road: Option<&'static str>,
        school: Option<&'static str>,
    ) -> Self {
        self.living_street = living_street;
        self.pedestrian = pedestrian;
        self.bicycle_road = bicycle_road;
        self.school = school;
        self
    }

    fn get(&self, kind: &str) -> Option<&'static str> {
        match kind {
            "urban" | "nsl_restricted" => self.urban,
            "rural" | "nsl_single" => self.rural,
            "nsl_dual" => self.dual.or(self.motorway),
            "motorway" => self.motorway,
            "motorroad" => self.motorroad.or(self.dual).or(self.rural),
            "express" | "expressway" => self.motorroad.or(self.motorway),
            "living_street" => self.living_street,
            "pedestrian" | "pedestrian_zone" => self.pedestrian,
            "bicycle_road" | "cyclestreet" | "cycle_street" => self.bicycle_road,
            "school" | "school_zone" => self.school,
            _ => None,
        }
    }
}

/// Compact built-in table of statutory national road speed defaults.
/// Builders may extend or override this table at runtime via `--default-speeds`.
const STATUTORY_SPEEDS: &[StatutorySpeeds] = &[
    // Europe
    StatutorySpeeds::kmh("AT", Some("50"), Some("100"), None, Some("100"), Some("130")).with_streets(Some("walk"), Some("walk"), Some("30"), None),
    StatutorySpeeds::kmh("BE", Some("50"), Some("90"), Some("120"), Some("120"), Some("120")).with_streets(Some("20"), Some("walk"), Some("30"), None),
    StatutorySpeeds::kmh("BE-BRU", Some("30"), Some("70"), Some("120"), Some("120"), Some("120")).with_streets(Some("20"), Some("walk"), Some("30"), None),
    StatutorySpeeds::kmh("BE-VLG", Some("50"), Some("70"), Some("120"), Some("120"), Some("120")).with_streets(Some("20"), Some("walk"), Some("30"), None),
    StatutorySpeeds::kmh("BE-WAL", Some("50"), Some("90"), Some("120"), Some("120"), Some("120")).with_streets(Some("20"), Some("walk"), Some("30"), None),
    StatutorySpeeds::kmh("BG", Some("50"), Some("90"), None, Some("120"), Some("140")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("BY", Some("60"), Some("90"), None, None, Some("110")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("CH", Some("50"), Some("80"), None, Some("100"), Some("120")).with_streets(Some("20"), Some("walk"), None, None),
    StatutorySpeeds::kmh("CZ", Some("50"), Some("90"), None, Some("110"), Some("130")).with_streets(Some("20"), Some("20"), None, None),
    StatutorySpeeds::kmh("DE", Some("50"), Some("100"), None, Some("100"), Some("none")).with_streets(Some("walk"), Some("walk"), Some("30"), None),
    StatutorySpeeds::kmh("DK", Some("50"), Some("80"), None, None, Some("130")).with_streets(Some("15"), None, None, None),
    StatutorySpeeds::kmh("EE", Some("50"), Some("90"), None, None, Some("110")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("ES", Some("30"), Some("90"), None, None, Some("120")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("FI", Some("50"), Some("80"), None, None, Some("120")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("FR", Some("50"), Some("80"), Some("110"), Some("110"), Some("130")).with_streets(Some("20"), Some("walk"), None, None),
    StatutorySpeeds::mph("GB", Some("30 mph"), Some("60 mph"), Some("70 mph"), Some("70 mph")),
    StatutorySpeeds::kmh("GR", Some("50"), Some("90"), None, Some("110"), Some("130")),
    StatutorySpeeds::kmh("HR", Some("50"), Some("90"), None, Some("110"), Some("130")),
    StatutorySpeeds::kmh("HU", Some("50"), Some("90"), None, Some("110"), Some("130")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("IE", Some("50"), Some("80"), Some("100"), None, Some("120")),
    StatutorySpeeds::kmh("IS", Some("50"), Some("90"), None, None, None),
    StatutorySpeeds::kmh("IT", Some("50"), Some("90"), Some("110"), Some("110"), Some("130")),
    StatutorySpeeds::kmh("LT", Some("50"), Some("90"), None, Some("120"), Some("130")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("LU", Some("50"), Some("90"), None, None, Some("130")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("LV", Some("50"), Some("90"), None, None, None).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("NL", Some("50"), Some("80"), None, Some("100"), Some("130")).with_streets(Some("15"), None, None, None),
    StatutorySpeeds::kmh("NO", Some("50"), Some("80"), None, None, Some("110")).with_streets(Some("walk"), Some("walk"), None, None),
    StatutorySpeeds::kmh("PL", Some("50"), Some("90"), Some("100"), Some("120"), Some("140")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("PT", Some("50"), Some("90"), None, Some("100"), Some("120")),
    StatutorySpeeds::kmh("RO", Some("50"), Some("90"), None, Some("120"), Some("130")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("RS", Some("50"), Some("80"), None, Some("100"), Some("130")),
    StatutorySpeeds::kmh("RU", Some("60"), Some("90"), None, None, Some("110")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("SE", Some("50"), Some("70"), None, None, Some("110")).with_streets(Some("walk"), Some("walk"), None, None),
    StatutorySpeeds::kmh("SI", Some("50"), Some("90"), None, Some("110"), Some("130")).with_streets(Some("10"), None, None, None),
    StatutorySpeeds::kmh("SK", Some("50"), Some("90"), None, Some("130"), Some("130")).with_streets(Some("20"), None, None, None),
    StatutorySpeeds::kmh("TR", Some("50"), Some("90"), Some("110"), None, Some("130")),
    StatutorySpeeds::kmh("UA", Some("50"), Some("90"), Some("110"), None, Some("130")).with_streets(Some("20"), None, None, None),
    // Americas
    StatutorySpeeds::kmh("AR", Some("40"), Some("110"), Some("120"), None, Some("130")).with_streets(None, None, None, Some("20")),
    StatutorySpeeds::kmh("BR", Some("60"), Some("100"), Some("110"), None, Some("110")),
    StatutorySpeeds::kmh("CA", Some("50"), Some("80"), None, None, Some("100")),
    StatutorySpeeds::kmh("CA-AB", Some("50"), Some("100"), None, None, Some("110")),
    StatutorySpeeds::kmh("CA-BC", Some("50"), Some("80"), None, None, Some("100")),
    StatutorySpeeds::kmh("CA-ON", Some("50"), Some("80"), None, None, Some("100")),
    StatutorySpeeds::kmh("CA-QC", Some("50"), Some("90"), None, None, Some("100")),
    StatutorySpeeds::kmh("CL", Some("50"), Some("100"), Some("120"), None, Some("120")),
    StatutorySpeeds::kmh("CO", Some("50"), Some("90"), Some("120"), None, Some("120")),
    StatutorySpeeds::kmh("MX", Some("50"), Some("80"), None, None, Some("110")),
    StatutorySpeeds::kmh("PE", Some("50"), Some("80"), None, None, Some("100")),
    StatutorySpeeds::mph("US", Some("25 mph"), Some("55 mph"), Some("65 mph"), Some("65 mph")).with_streets(None, None, None, Some("20 mph")),
    StatutorySpeeds::kmh("UY", Some("45"), Some("90"), None, None, Some("110")),
    // Asia-Pacific & Middle East
    StatutorySpeeds::kmh("AE", Some("60"), Some("100"), None, None, Some("120")),
    StatutorySpeeds::kmh("AU", Some("50"), Some("100"), None, None, Some("110")),
    StatutorySpeeds::kmh("AU-NT", Some("50"), Some("110"), None, None, Some("130")),
    StatutorySpeeds::kmh("AU-WA", Some("50"), Some("110"), None, None, Some("110")),
    StatutorySpeeds::kmh("CN", Some("50"), Some("70"), None, None, Some("120")),
    StatutorySpeeds::kmh("HK", Some("50"), Some("50"), None, Some("70"), Some("70")),
    StatutorySpeeds::kmh("ID", Some("50"), Some("80"), None, None, Some("100")),
    StatutorySpeeds::kmh("IL", Some("50"), Some("80"), Some("90"), Some("90"), Some("110")),
    StatutorySpeeds::kmh("IN", Some("50"), Some("80"), None, None, Some("120")),
    StatutorySpeeds::kmh("JP", Some("40"), Some("60"), None, Some("100"), Some("100")),
    StatutorySpeeds::kmh("KR", Some("50"), Some("60"), Some("80"), None, Some("100")),
    StatutorySpeeds::kmh("MY", Some("60"), Some("90"), None, None, Some("110")),
    StatutorySpeeds::kmh("NZ", Some("50"), Some("100"), None, None, Some("100")),
    StatutorySpeeds::kmh("PH", Some("40"), Some("80"), None, None, Some("100")),
    StatutorySpeeds::kmh("SA", Some("80"), Some("120"), None, None, Some("120")),
    StatutorySpeeds::kmh("SG", Some("50"), Some("50"), None, Some("90"), Some("90")),
    StatutorySpeeds::kmh("TH", Some("80"), Some("90"), None, None, Some("120")),
    StatutorySpeeds::kmh("TW", Some("50"), Some("50"), None, Some("90"), Some("110")),
    StatutorySpeeds::kmh("VN", Some("50"), Some("80"), Some("90"), None, Some("120")),
    // Africa
    StatutorySpeeds::kmh("EG", Some("60"), Some("90"), None, None, Some("100")),
    StatutorySpeeds::kmh("KE", Some("50"), Some("100"), None, None, Some("110")),
    StatutorySpeeds::kmh("MA", Some("60"), Some("100"), None, None, Some("120")),
    StatutorySpeeds::kmh("NG", Some("50"), Some("80"), None, None, Some("100")),
    StatutorySpeeds::kmh("ZA", Some("60"), Some("100"), None, None, Some("120")),
];

/// Countries/territories using mph where no full statutory row is listed above.
const MPH_COUNTRIES: &[&str] = &["AS", "BS", "BZ", "GG", "GU", "IM", "JE", "LR", "MM", "PR", "VI"];

fn statutory_entry(code: &str) -> Option<&'static StatutorySpeeds> {
    STATUTORY_SPEEDS.iter().find(|entry| entry.code == code)
}

/// Optional external table of national default speeds loaded from a TSV file
/// (`CODE\tKIND\tSPEED` per line, `#` comments ignored).
#[derive(Clone, Debug, Default)]
pub struct DefaultSpeeds {
    entries: std::collections::HashMap<(String, String), String>,
}

fn class_for_kind(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "motorway" | "rural motorway" | "motorway_link" | "trunk" | "trunk_link" | "motorroad" | "rural motorroad" | "express" | "expressway"
        | "rural expressway" => "motorway",
        "primary" => "primary",
        _ => "residential",
    }
}

impl DefaultSpeeds {
    /// Parses a tab-separated default-speeds file.
    pub fn parse_tsv(text: &str) -> anyhow::Result<Self> {
        let mut entries = std::collections::HashMap::new();
        for (idx, raw) in text.lines().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let line = raw.trim_matches(|c| c == ' ' || c == '\r' || c == '\n');
            let mut fields = line.split('\t');
            let (Some(code), Some(kind), Some(speed), None) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
                anyhow::bail!("default speeds line {}: expected 3 tab-separated columns (CODE\\tKIND\\tSPEED)", idx + 1);
            };
            let (code, kind, speed) = (code.trim(), kind.trim(), speed.trim());
            if code.is_empty() || kind.is_empty() || speed.is_empty() {
                anyhow::bail!("default speeds line {}: empty column", idx + 1);
            }
            anyhow::ensure!(
                parse_speed(speed, class_for_kind(kind)).is_some(),
                "default speeds line {}: invalid speed {speed:?} for kind {kind:?}",
                idx + 1
            );
            entries.insert((code.to_ascii_uppercase(), kind.to_ascii_lowercase()), speed.to_string());
        }
        Ok(Self { entries })
    }

    /// Loads a tab-separated default-speeds file from disk.
    pub fn load(path: &std::path::Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("reading default speeds {}: {e}", path.display()))?;
        Self::parse_tsv(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn lookup<'a>(&'a self, code: &str, country: &str, names: &[&str]) -> Option<&'a str> {
        [code, country]
            .iter()
            .find_map(|c| names.iter().find_map(|n| self.entries.get(&((*c).to_string(), (*n).to_string()))))
            .map(String::as_str)
    }

    fn uses_mph(&self, code: &str, country: &str) -> Option<bool> {
        self.lookup(code, country, &["urban", "other"])
            .map(|s| s.trim_end().to_ascii_lowercase().ends_with("mph"))
    }
}

static HAS_DEFAULT_SPEEDS_OVERRIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static DEFAULT_SPEEDS_OVERRIDE: std::sync::RwLock<Option<DefaultSpeeds>> = std::sync::RwLock::new(None);

/// Loads an external default-speeds TSV file to override built-in statutory defaults
/// for subsequent builds in this process.
pub fn load_default_speeds(path: &std::path::Path) -> anyhow::Result<usize> {
    let table = DefaultSpeeds::load(path)?;
    let count = table.len();
    *DEFAULT_SPEEDS_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = Some(table);
    HAS_DEFAULT_SPEEDS_OVERRIDE.store(true, std::sync::atomic::Ordering::Release);
    Ok(count)
}

/// A speed named by a country's code: `DE:urban`, `BE-VLG:rural`, `CA:ON:urban`
/// (a province), `GB:nsl_single`, `DE:zone30`, `DE:zone:30`, `DE:30`. None for
/// a code not present in the statutory defaults (or custom override). `ES:urban`
/// uses the way's layout.
pub fn default_speed(v: &str, w: &(impl Tags + ?Sized), backward: bool) -> Option<f32> {
    if HAS_DEFAULT_SPEEDS_OVERRIDE.load(std::sync::atomic::Ordering::Acquire) {
        let guard = DEFAULT_SPEEDS_OVERRIDE.read().unwrap_or_else(|e| e.into_inner());
        default_speed_with(v, w, backward, guard.as_ref())
    } else {
        default_speed_with(v, w, backward, None)
    }
}

fn upper_code_into<'a>(buf: &'a mut [u8; 32], c: &str, sub: Option<&str>) -> std::borrow::Cow<'a, str> {
    let total = c.len() + sub.map_or(0, |s| 1 + s.len());
    if c.is_ascii() && sub.is_none_or(str::is_ascii) && total <= buf.len() {
        for (dst, &src) in buf[..c.len()].iter_mut().zip(c.as_bytes()) {
            *dst = src.to_ascii_uppercase();
        }
        if let Some(s) = sub {
            buf[c.len()] = b'-';
            for (dst, &src) in buf[c.len() + 1..total].iter_mut().zip(s.as_bytes()) {
                *dst = src.to_ascii_uppercase();
            }
        }
        std::borrow::Cow::Borrowed(std::str::from_utf8(&buf[..total]).unwrap())
    } else if let Some(s) = sub {
        std::borrow::Cow::Owned(format!("{}-{}", c.to_ascii_uppercase(), s.to_ascii_uppercase()))
    } else {
        std::borrow::Cow::Owned(c.to_ascii_uppercase())
    }
}

fn lower_into<'a>(buf: &'a mut [u8; 64], prefix: &str, s: &str) -> std::borrow::Cow<'a, str> {
    let total = prefix.len() + s.len();
    if s.is_ascii() && prefix.is_ascii() && total <= buf.len() {
        buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
        for (dst, &src) in buf[prefix.len()..total].iter_mut().zip(s.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        std::borrow::Cow::Borrowed(std::str::from_utf8(&buf[..total]).unwrap())
    } else if prefix.is_empty() {
        std::borrow::Cow::Owned(s.to_ascii_lowercase())
    } else {
        std::borrow::Cow::Owned(format!("{prefix}{}", s.to_ascii_lowercase()))
    }
}

/// As [`default_speed`], checking an explicit custom `DefaultSpeeds` table before
/// falling back to the built-in statutory defaults.
pub fn default_speed_with(v: &str, w: &(impl Tags + ?Sized), backward: bool, custom: Option<&DefaultSpeeds>) -> Option<f32> {
    let highway = w.tag("highway").unwrap_or("");
    let v = v.split(';').next().unwrap_or("").trim();
    let mut it = v.split(':').map(str::trim);
    let mut code_buf = [0u8; 32];
    let mut kind_buf = [0u8; 64];
    let (code, kind) = match (it.next(), it.next(), it.next(), it.next()) {
        (Some(c), Some(k), None, None) => (upper_code_into(&mut code_buf, c, None), lower_into(&mut kind_buf, "", k)),
        (Some(c), Some(z), Some(n), None) if z.eq_ignore_ascii_case("zone") => (upper_code_into(&mut code_buf, c, None), lower_into(&mut kind_buf, "zone", n)),
        (Some(c), Some(s), Some(k), None) if s.len() <= 3 && s.chars().all(|ch| ch.is_ascii_alphanumeric()) => {
            (upper_code_into(&mut code_buf, c, Some(s)), lower_into(&mut kind_buf, "", k))
        }
        _ => return None,
    };
    if code.chars().take(2).filter(char::is_ascii_alphabetic).count() < 2 {
        return None;
    }
    let country = code.split('-').next().unwrap_or(code.as_ref());
    if let Some(table) = custom {
        let names: &[&str] = match kind.as_ref() {
            "urban" => &["urban"],
            "rural" | "nsl_single" => &["rural", "nsl_single", "other"],
            "nsl_dual" => &["nsl_dual", "dual carriageway", "rural dual carriageway"],
            "nsl_restricted" => &["nsl_restricted", "restricted road", "urban"],
            "motorway" => &["motorway", "rural motorway"],
            "motorroad" => &["motorroad", "rural motorroad"],
            "express" | "expressway" => &["express", "expressway", "rural expressway", "motorway", "rural motorway"],
            "living_street" => &["living_street", "living street"],
            "pedestrian" | "pedestrian_zone" => &["pedestrian", "pedestrian_zone", "pedestrian zone"],
            "bicycle_road" | "cyclestreet" | "cycle_street" => &["bicycle_road", "cyclestreet", "cycle_street", "cycle street"],
            "school" | "school_zone" => &["school", "school_zone", "school zone"],
            _ => &[],
        };
        let mut colon_buf = [0u8; 64];
        let speed = if !names.is_empty() {
            table.lookup(&code, country, names)
        } else if let Some(digits) = kind.strip_prefix("zone").filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit())) {
            let colon = lower_into(&mut colon_buf, "zone:", digits);
            table.lookup(&code, country, &[kind.as_ref(), colon.as_ref()])
        } else {
            table.lookup(&code, country, &[kind.as_ref()])
        };
        if let Some(parsed) = speed.and_then(|s| parse_speed(s, highway)) {
            return Some(parsed);
        }
    }
    if code == "ES" && kind == "urban" {
        return Some(spanish_urban_speed(w, backward));
    }
    // A zone's or a code's own number, in the country's units: DE:zone30 is
    // 30 km/h, GB:zone20 20 mph.
    let digits = kind.strip_prefix("zone").unwrap_or(kind.as_ref());
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        let mph = custom.and_then(|t| t.uses_mph(&code, country)).unwrap_or_else(|| {
            statutory_entry(&code)
                .or_else(|| statutory_entry(country))
                .map(|e| e.mph)
                .unwrap_or_else(|| MPH_COUNTRIES.contains(&country))
        });
        let n: f32 = digits.parse().ok()?;
        let kmh = if mph { n * 1.609344 } else { n };
        return (kmh.is_finite() && kmh > 0.0).then_some(kmh.min(150.0));
    }
    if kind == "walk" {
        return Some(6.0);
    }
    [code.as_ref(), country]
        .iter()
        .find_map(|c| statutory_entry(c).and_then(|entry| entry.get(&kind)))
        .and_then(|s| parse_speed(s, highway))
}

/// RD 970/2020's 20/30/50 urban layout rules, only for an explicit ES:urban
/// code. A missing sidewalk does not establish a single-platform street.
fn spanish_urban_speed(w: &(impl Tags + ?Sized), backward: bool) -> f32 {
    if has(w, "highway", &["living_street", "pedestrian"]) {
        return 20.0;
    }
    let oneway = has(w, "oneway", ONEWAYS) || (is_roundabout(w) && !has(w, "oneway", &["no", "false", "0"]));
    let count = |key: &str| w.tag(key).and_then(|v| v.trim().parse::<u8>().ok()).filter(|&n| n > 0);
    let directional = count(if backward { "lanes:backward" } else { "lanes:forward" });
    let per_direction = directional.or_else(|| {
        let total = lanes(w)?.saturating_sub(count("lanes:both_ways").unwrap_or(0));
        Some(if oneway {
            total
        } else if let Some(other) = count(if backward { "lanes:forward" } else { "lanes:backward" }) {
            total.saturating_sub(other)
        } else {
            total / 2
        })
    });
    if per_direction.is_some_and(|n| n >= 2) { 50.0 } else { 30.0 }
}

/// The lane count, when it's tagged (the total, both ways).
pub fn lanes(w: &(impl Tags + ?Sized)) -> Option<u8> {
    let t = w.tag("lanes")?.trim();
    let len = t.bytes().take_while(u8::is_ascii_digit).count();
    t[..len].parse::<u8>().ok().filter(|&n| n > 0)
}

/// The lanes for a street's traffic level, which counts them as on a two-way
/// street: every lane of a one-way carries the rider's direction, so two lanes
/// one way count as four, as Furth's tables read lanes per direction.
/// A divided road's carriageways are one-ways too, and count the same way.
pub fn traffic_lanes(w: &(impl Tags + ?Sized)) -> Option<u8> {
    let n = lanes(w)?;
    Some(if has(w, "oneway", ONEWAYS) { n.saturating_mul(2) } else { n })
}

pub fn is_roundabout(w: &(impl Tags + ?Sized)) -> bool {
    has(w, "junction", &["roundabout", "circular"])
}

// ---------------------------------------------------------------- GraphHopper's bike access
/// Highways GraphHopper's bike profile considers at all.
const BIKE_HIGHWAYS: &[&str] = &[
    "living_street",
    "steps",
    "cycleway",
    "path",
    "footway",
    "platform",
    "pedestrian",
    "track",
    "service",
    "residential",
    "unclassified",
    "road",
    "bridleway",
    "motorway",
    "motorway_link",
    "trunk",
    "trunk_link",
    "primary",
    "primary_link",
    "secondary",
    "secondary_link",
    "tertiary",
    "tertiary_link",
];

/// The most specific restriction tag present decides (GraphHopper's getFirstValue).
fn first_value<'a, W: Tags + ?Sized>(w: &'a W, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| w.tag(k)).map(|v| v.split(';').next().unwrap_or("").trim())
}

/// Whether a bike may use the way at all (GraphHopper's getAccess).
pub fn bike_way_access(w: &(impl Tags + ?Sized)) -> bool {
    let hw = w.tag("highway").unwrap_or("");
    if hw == "busway" {
        return has(w, "bicycle", &["yes", "designated", "permissive"]);
    }
    if !BIKE_HIGHWAYS.contains(&hw) {
        return false;
    }
    if first_value(w, &["bicycle"]).is_some_and(|v| BIKE_RESTRICTED.contains(&v)) {
        return false;
    }
    if is(w, "bicycle", "dismount") {
        return true;
    }
    // A cycleway is for bikes, unless its general access closes it and
    // nothing opens it to bikes (`access=private`, no `bicycle=yes`), whereas
    // GraphHopper lets any cycleway through.
    if hw == "cycleway" {
        return first_value(w, &["bicycle"]).is_some_and(|v| INTENDED.contains(&v))
            || !first_value(w, &["access"]).is_some_and(|v| BIKE_RESTRICTED.contains(&v));
    }
    if let Some(v) = first_value(w, &["bicycle", "access"]) {
        if BIKE_RESTRICTED.contains(&v) {
            return false;
        }
        if INTENDED.contains(&v) {
            return true;
        }
    }
    !(hw == "motorway" || hw == "motorway_link" || is(w, "motorroad", "yes"))
}

/// Which ways along the way a bike may ride: (forward, backward), after oneways.
pub fn bike_directions(w: &(impl Tags + ?Sized)) -> (bool, bool) {
    let r = BIKE_RESTRICTED;
    let oneway = (has(w, "oneway", ONEWAYS) && !is(w, "oneway", "-1") && !has(w, "bicycle:backward", INTENDED))
        || (is(w, "oneway", "-1") && !has(w, "bicycle:forward", INTENDED))
        || has(w, "oneway:bicycle", ONEWAYS)
        || (has(w, "vehicle:backward", r) && !has(w, "bicycle:forward", INTENDED))
        || (has(w, "vehicle:forward", r) && !has(w, "bicycle:backward", INTENDED))
        || has(w, "bicycle:forward", r)
        || has(w, "bicycle:backward", r);
    // A contraflow lane or track lifts the one-way, however it's said: an
    // `opposite_*` value on any key, or a lane whose own `:oneway` runs
    // against the street's flow or both ways. GraphHopper also lifts it for
    // any `cycleway:both` (lanes with the flow on both sides of a one-way
    // street included) and lets a side's `:oneway=-1` reverse the whole
    // street; neither is what the tags say (docs/TAGS.md, Differences).
    let opp = &["opposite", "opposite_lane", "opposite_track", "opposite_share_busway"];
    let flow_back = is(w, "oneway", "-1") || is(w, "oneway:bicycle", "-1");
    let contraflow = |side: Side| match side_oneway(w, side) {
        Some("no") => true,
        Some("-1") => !flow_back,
        Some(v) => flow_back && ONEWAYS.contains(&v),
        None => false,
    };
    let lifted = is(w, "oneway:bicycle", "no")
        || ["cycleway", "cycleway:both", "cycleway:left", "cycleway:right"].iter().any(|k| has(w, k, opp))
        || [Side::Left, Side::Right]
            .into_iter()
            .any(|side| !matches!(side_value(w, side), "" | "no" | "separate") && contraflow(side));
    if (oneway || is_roundabout(w)) && !lifted {
        let backward = flow_back || has(w, "vehicle:forward", r) || has(w, "bicycle:forward", r);
        if backward { (false, true) } else { (true, false) }
    } else {
        (true, true)
    }
}

/// Highways GraphHopper lets someone on foot use (FootAccessParser).
const FOOT_HIGHWAYS: &[&str] = &[
    "footway",
    "path",
    "steps",
    "pedestrian",
    "living_street",
    "track",
    "residential",
    "service",
    "platform",
    "trunk",
    "trunk_link",
    "primary",
    "primary_link",
    "secondary",
    "secondary_link",
    "tertiary",
    "tertiary_link",
    "cycleway",
    "unclassified",
    "road",
    "bridleway",
];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sidewalk {
    OnRoad,
    Separate,
    Absent,
    Unknown,
}

/// Resolve each side independently: side > both > plain. A separately
/// mapped sidewalk is not on this road (GraphHopper #712); unknown keeps
/// today's untagged-road priority. One on-road side is enough for the way.
pub fn sidewalks(w: &(impl Tags + ?Sized)) -> [Sidewalk; 2] {
    [("sidewalk:left", "left"), ("sidewalk:right", "right")].map(|(key, side)| {
        match w.tag(key).or_else(|| w.tag("sidewalk:both")).or_else(|| w.tag("sidewalk")) {
            Some("yes" | "both") => Sidewalk::OnRoad,
            Some(v @ ("left" | "right")) => {
                if v == side {
                    Sidewalk::OnRoad
                } else {
                    Sidewalk::Absent
                }
            }
            Some("separate") => Sidewalk::Separate,
            Some("no" | "none") => Sidewalk::Absent,
            _ => Sidewalk::Unknown,
        }
    })
}

/// The graph's two two-bit sidewalk facts, in original OSM orientation.
pub(crate) fn way_sides(w: &(impl Tags + ?Sized)) -> u8 {
    let [left, right] = sidewalks(w).map(|side| match side {
        Sidewalk::Unknown => 0,
        Sidewalk::OnRoad => 1,
        Sidewalk::Absent | Sidewalk::Separate => 2,
    });
    left | (right << 2)
}

/// GraphHopper's foot access (FootAccessParser): which ways along the way
/// someone on foot may go, (forward, backward), or None when not at all.
pub fn foot_access(w: &(impl Tags + ?Sized)) -> Option<(bool, bool)> {
    let hw = w.tag("highway")?;
    if hw == "via_ferrata" || (hw == "busway" && !has(w, "foot", &["yes", "designated", "permissive"])) {
        return None;
    }
    // Directional foot tags override general foot/access values independently.
    // As in GraphHopper's foot parser, any intended semicolon item wins.
    let permission = |value: &str| {
        if value.split(';').any(|v| INTENDED.contains(&v.trim())) {
            Some(true)
        } else if value.split(';').any(|v| FOOT_RESTRICTED.contains(&v.trim())) {
            Some(false)
        } else {
            None
        }
    };
    let allowed = ["foot", "access"]
        .iter()
        .find_map(|k| w.tag(k))
        .and_then(permission)
        .unwrap_or_else(|| sidewalks(w).contains(&Sidewalk::OnRoad) || (FOOT_HIGHWAYS.contains(&hw) && !is(w, "motorroad", "yes")));
    // GraphHopper reads a way's own oneway on foot only on steps. Sidewinder reads
    // it on footways too: there the traffic is walkers, as at a border's
    // inspection lanes. Not on paths (often a mountain bike's direction) or
    // pedestrian streets (their delivery traffic's).
    let walkers_oneway = matches!(hw, "steps" | "footway") && has(w, "oneway", ONEWAYS) && !is(w, "oneway:foot", "no");
    let one_way = has(w, "oneway:foot", ONEWAYS) || walkers_oneway;
    let reverse = is(w, "oneway:foot", "-1") || (walkers_oneway && !has(w, "oneway:foot", ONEWAYS) && is(w, "oneway", "-1"));
    let forward = w.tag("foot:forward").and_then(permission).unwrap_or(allowed && (!one_way || !reverse));
    let backward = w.tag("foot:backward").and_then(permission).unwrap_or(allowed && (!one_way || reverse));
    (forward || backward).then_some((forward, backward))
}

/// Stack-allocated weight -> priority-code map (at most a handful of distinct weights).
struct PriorityMap {
    entries: [(u32, i32); 8],
    len: usize,
}

impl PriorityMap {
    fn new() -> Self {
        let mut entries = [(0, 0); 8];
        entries[0] = (0, UNCHANGED);
        Self { entries, len: 1 }
    }

    fn put(&mut self, k: u32, c: i32) {
        if let Some(e) = self.entries[..self.len].iter_mut().find(|e| e.0 == k) {
            e.1 = c;
            return;
        }
        assert!(self.len < self.entries.len(), "PriorityMap capacity exceeded");
        self.entries[self.len] = (k, c);
        self.len += 1;
        self.entries[..self.len].sort_by_key(|e| e.0);
    }

    fn last(&self) -> i32 {
        self.entries[self.len - 1].1
    }

    fn get_mut(&mut self, k: u32) -> Option<&mut (u32, i32)> {
        self.entries[..self.len].iter_mut().find(|e| e.0 == k)
    }
}

/// GraphHopper's foot_priority (FootPriorityParser) as its code, for the way
/// off any walking route. On one, GraphHopper makes it UNCHANGED whatever
/// this says, which the cost model applies.
pub fn foot_priority(w: &(impl Tags + ?Sized)) -> u8 {
    let hw = w.tag("highway").unwrap_or("");
    // weight → code; the highest weight wins, a later put overwrites.
    let mut map = PriorityMap::new();
    if is(w, "foot", "designated") {
        map.put(100, PREFER);
    }
    if is(w, "foot", "use_sidepath") {
        map.put(100, VERY_BAD);
    }
    let ms = match (maxspeed(w, false), maxspeed(w, true)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None, // GraphHopper: a missing speed is infinite, and max() keeps it missing
    };
    let safe = matches!(
        hw,
        "footway" | "path" | "steps" | "pedestrian" | "living_street" | "track" | "residential" | "service" | "platform"
    );
    let avoid = match hw {
        "motorway" | "motorway_link" | "trunk" | "trunk_link" => Some(REACH_DESTINATION),
        "primary" | "primary_link" | "secondary" | "secondary_link" => Some(BAD),
        "tertiary" | "tertiary_link" => Some(AVOID),
        _ => None,
    };
    let sides = sidewalks(w);
    let no_sidewalk = !sides.contains(&Sidewalk::OnRoad) && sides.iter().any(|s| matches!(s, Sidewalk::Absent | Sidewalk::Separate));
    if safe || ms.is_some_and(|s| s <= 20.0) {
        map.put(40, PREFER);
        if has(w, "tunnel", INTENDED) {
            map.put(40, if no_sidewalk { AVOID } else { UNCHANGED });
        }
    } else if ms.is_some_and(|s| s > 50.0) || avoid.is_some() {
        if no_sidewalk {
            map.put(40, avoid.unwrap_or(BAD));
        } else {
            map.put(40, avoid.map_or(AVOID, |c| better(better(c))));
        }
    } else if no_sidewalk {
        map.put(40, AVOID);
    }
    if has(w, "bicycle", &["official", "designated"]) {
        map.put(44, SLIGHT_AVOID);
    }
    map.last() as u8
}

/// A length as GraphHopper reads one (OSMValueExtractor.stringToMeter): "2.5",
/// "2.5 m", "8'6\"", "250 cm", "~3 m" (read as 80% of it). None when it can't be read.
fn metres(raw: &str) -> Option<f64> {
    let mut v: String = raw.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    for unit in ["meters", "meter", "mtrs", "mtr", "mt", "m."] {
        v = v.replace(unit, "m");
    }
    v = v.replace('"', "in").replace("''", "in").replace('\'', "ft").replace("feet", "ft");
    let invalid = v.is_empty()
        || v.starts_with("default")
        || ["none", "unknown", "unsigned", "fixme", "small"].contains(&v.as_str())
        || v.contains("unrestricted")
        || v.contains("narrow")
        || v.starts_with('〜')
        || v.contains([';', ':', '(', '>', '<', '-', ',']);
    if invalid {
        return None;
    }
    let mut factor = 1.0;
    let mut offset = 0.0;
    if v.starts_with('~') || v.contains("approx") {
        v = v.replace('~', "").replace("approx", "");
        factor = 0.8;
    }
    if v.ends_with("in") {
        let start = v.find("ft").map_or(0, |i| i + 2);
        offset = v.get(start..v.len() - 2)?.parse::<f64>().ok()? * 0.0254;
        v.truncate(start);
    }
    if let Some(n) = v.strip_suffix("ft") {
        v = n.to_string();
        factor *= 0.3048;
    } else if let Some(n) = v.strip_suffix("cm") {
        v = n.to_string();
        factor *= 0.01;
    } else if let Some(n) = v.strip_suffix('m') {
        v = n.to_string();
    }
    if v.is_empty() {
        return Some(offset);
    }
    v.parse::<f64>().ok().map(|x| x * factor + offset)
}

/// GraphHopper's max_width in decimetres, from maxwidth, maxwidth:physical or
/// width (the first tagged); NO_WIDTH when there's none, or it's 12.7 m or more.
pub fn max_width_dm(w: &(impl Tags + ?Sized)) -> u8 {
    let Some(v) = ["maxwidth", "maxwidth:physical", "width"].iter().find_map(|k| w.tag(k)) else {
        return NO_WIDTH;
    };
    match metres(v) {
        Some(m) if m.is_finite() && m >= 0.0 && (m * 10.0).round() < 127.0 => (m * 10.0).round() as u8,
        _ => NO_WIDTH,
    }
}

// ---------------------------------------------------------------- GraphHopper's bike priority
// PriorityCode values ×10: EXCLUDE 0, REACH_DESTINATION 1, VERY_BAD 3, BAD 5, AVOID_MORE 6,
// AVOID 8, SLIGHT_AVOID 9, UNCHANGED 10, SLIGHT_PREFER 11, PREFER 12, VERY_NICE 13, BEST 15.
const CODES: [i32; 12] = [0, 1, 3, 5, 6, 8, 9, 10, 11, 12, 13, 15];
const REACH_DESTINATION: i32 = 1;
const VERY_BAD: i32 = 3;
const BAD: i32 = 5;
const AVOID_MORE: i32 = 6;
const AVOID: i32 = 8;
const SLIGHT_AVOID: i32 = 9;
const UNCHANGED: i32 = 10;
const SLIGHT_PREFER: i32 = 11;
const PREFER: i32 = 12;
const VERY_NICE: i32 = 13;
const BEST: i32 = 15;

fn worse(c: i32) -> i32 {
    CODES.iter().rev().find(|&&x| x < c).copied().unwrap_or(0)
}
fn better(c: i32) -> i32 {
    CODES.iter().find(|&&x| x > c).copied().unwrap_or(BEST)
}

pub fn is_bike_designated(w: &(impl Tags + ?Sized)) -> bool {
    has(w, "bicycle", &["designated", "official"])
        || is(w, "segregated", "yes")
        || is(w, "bicycle_road", "yes")
        || is(w, "cyclestreet", "yes")
        || ["cycleway", "cycleway:left", "cycleway:both", "cycleway:right"]
            .iter()
            .any(|k| is(w, k, "track"))
        || ["cycleway:bicycle", "cycleway:both:bicycle", "cycleway:left:bicycle", "cycleway:right:bicycle"]
            .iter()
            .any(|k| is(w, k, "designated"))
}

fn class_value(v: &str) -> i32 {
    match v.trim().parse::<i32>() {
        Ok(3) => BEST,
        Ok(2) => VERY_NICE,
        Ok(1) => PREFER,
        Ok(-1) => AVOID,
        Ok(-2) => BAD,
        Ok(-3) => REACH_DESTINATION,
        _ => UNCHANGED,
    }
}

/// GraphHopper's bike_priority for a way (BikePriorityParser: the bike profile's
/// preferences), as a factor: 1.0 is neutral.
pub fn bike_priority(w: &(impl Tags + ?Sized)) -> f32 {
    let hw = w.tag("highway").unwrap_or("");
    // weight → code; the highest weight wins, a later put overwrites.
    let mut map = PriorityMap::new();
    let designated = is_bike_designated(w);
    if designated {
        let good_surface = is(w, "tracktype", "grade1") || has(w, "surface", &["paved", "asphalt", "concrete"]);
        if hw == "path" || (hw == "track" && good_surface) {
            map.put(100, VERY_NICE);
        } else {
            map.put(100, PREFER);
        }
    }
    let ms = match (maxspeed(w, false), maxspeed(w, true)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None, // GraphHopper: a missing speed is infinite, and max() keeps it missing
    };
    let high_speed = ms.is_some_and(|s| s >= 71.0);
    let prefer = matches!(hw, "service" | "residential" | "unclassified" | "cycleway");
    let avoid = match hw {
        "motorway" | "motorway_link" | "trunk" | "trunk_link" => Some(REACH_DESTINATION),
        "secondary" | "secondary_link" | "bridleway" => Some(AVOID),
        "primary" | "primary_link" => Some(BAD),
        _ => None,
    };
    let tunnel = has(w, "tunnel", INTENDED);
    if hw == "cycleway" {
        if has(w, "foot", INTENDED) && !is(w, "segregated", "yes") {
            map.put(100, PREFER);
        } else {
            map.put(100, VERY_NICE);
        }
    } else if prefer || ms.is_some_and(|s| s <= 30.0) {
        if !high_speed {
            map.put(40, if tunnel { UNCHANGED } else { SLIGHT_PREFER });
        }
    } else if avoid.is_some() || (high_speed && hw != "track") {
        let code = avoid.unwrap_or(AVOID);
        if tunnel {
            let wc = worse(worse(code));
            map.put(50, if wc == 0 { REACH_DESTINATION } else { wc });
        } else {
            map.put(50, code);
        }
    }
    if is(w, "bicycle", "use_sidepath") {
        map.put(100, REACH_DESTINATION);
    } else if is(w, "bicycle", "optional_sidepath") {
        map.put(100, AVOID);
    }
    let cw = ["cycleway", "cycleway:left", "cycleway:both", "cycleway:right"].map(|k| w.tag(k));
    let pushing = matches!(hw, "footway" | "pedestrian" | "steps" | "platform" | "path") || is(w, "service", "parking_aisle");
    if cw.contains(&Some("track")) {
        map.put(100, VERY_NICE);
    } else if ["lane", "opposite_track", "shared_lane", "share_busway", "shoulder"]
        .iter()
        .any(|v| cw.contains(&Some(*v)))
    {
        let current = map.last();
        if current < PREFER {
            map.put(100, better(current));
        }
    } else if pushing {
        let mut p = SLIGHT_AVOID;
        if hw == "steps" {
            p = BAD;
        } else if has(w, "bicycle", &["yes", "permissive"]) {
            p = PREFER;
        } else if designated {
            p = VERY_NICE;
        }
        if is(w, "foot", "yes") && !is(w, "segregated", "yes") {
            p = worse(p);
        }
        map.put(100, p);
    }
    if is(w, "railway", "tram") {
        map.put(50, AVOID_MORE);
    }
    if let Some(v) = w.tag("class:bicycle:touring").or_else(|| w.tag("class:bicycle")) {
        let p = class_value(v);
        match map.get_mut(100) {
            Some(e) if e.1 >= p => {}
            Some(e) => e.1 = p,
            None => map.put(100, p),
        }
    }
    map.last() as f32 / 10.0
}

// ---------------------------------------------------------------- GraphHopper's bike speed
const PUSHING_SECTION_SPEED: f32 = 4.0;
const MIN_SPEED: f32 = 2.0;

fn surface_speed(s: &str) -> Option<f32> {
    Some(match s {
        // Chipseal is a sealed aggregate pavement; unhewn cobbles are uncut
        // stones, kept at the ordinary (not flattened) cobblestone ceiling.
        // OSM surface definitions: Tag:surface=chipseal and
        // Tag:surface=unhewn_cobblestone (see docs/TAGS.md).
        "paved" | "asphalt" | "concrete" | "chipseal" => 18.0,
        "cobblestone" | "unhewn_cobblestone" => 8.0,
        "cobblestone:flattened" => 10.0,
        "sett" => 12.0,
        "concrete:lanes" | "concrete:plates" | "paving_stones" | "paving_stones:30" | "wood" => 16.0,
        "unpaved" | "gravel" => 12.0,
        "compacted" | "fine_gravel" | "pebblestone" => 14.0,
        "dirt" | "earth" | "ground" | "metal" => 10.0,
        "grass" | "grass_paver" | "clay" => 8.0,
        "ice" => MIN_SPEED,
        "mud" | "salt" | "sand" => PUSHING_SECTION_SPEED,
        "laterite" => 6.0,
        _ => return None,
    })
}

fn tracktype_speed(t: &str) -> Option<f32> {
    Some(match t {
        "grade1" => 18.0,
        "grade2" => 14.0,
        "grade3" => 12.0,
        "grade4" => 10.0,
        "grade5" => PUSHING_SECTION_SPEED,
        _ => return None,
    })
}

fn highway_speed(hw: &str) -> f32 {
    match hw {
        "steps" => MIN_SPEED,
        "path" | "footway" | "platform" | "pedestrian" | "bridleway" => 6.0,
        "track" | "living_street" => 12.0,
        "cycleway" | "service" | "residential" | "unclassified" | "road" | "trunk" | "trunk_link" | "primary" | "primary_link" | "secondary"
        | "secondary_link" | "tertiary" | "tertiary_link" | "motorway" | "motorway_link" | "busway" => 18.0,
        _ => PUSHING_SECTION_SPEED,
    }
}

fn smoothness_factor(s: Option<&str>) -> f32 {
    match s {
        None | Some("excellent") | Some("good") => 1.0,
        Some("intermediate") => 0.9,
        Some("bad") => 0.7,
        Some("very_bad") => 0.4,
        Some("horrible") => 0.3,
        Some("very_horrible") => 0.1,
        Some("impassable") => 0.0,
        Some(_) => 0.7,
    }
}

/// GraphHopper's bike_average_speed (km/h), forward and backward, before hills.
pub fn bike_speed(w: &(impl Tags + ?Sized), on_bike_network: bool) -> (f32, f32) {
    let hw = w.tag("highway").unwrap_or("");
    let mut speed = highway_speed(hw);
    let mut surf = w.tag("surface").and_then(surface_speed);
    if let Some(t) = w.tag("tracktype").and_then(tracktype_speed) {
        surf = Some(surf.map_or(t, |s| s.min(t)));
    }
    let restricted = ["no", "agricultural", "forestry", "restricted", "military", "emergency", "private", "permit"];
    let pushing_restriction = w.tag("vehicle").is_some_and(|v| v.split(';').any(|x| restricted.contains(&x.trim())));
    let designated = on_bike_network || is_bike_designated(w);
    if (w.tag("surface").is_some() && surf.is_none())
        || is(w, "bicycle", "dismount")
        || is(w, "railway", "platform")
        || (pushing_restriction && !has(w, "bicycle", INTENDED))
    {
        speed = PUSHING_SECTION_SPEED;
    } else {
        let mut allowed = is(w, "bicycle", "yes") || designated;
        // Java's switch falls through: track → path/bridleway → footway/pedestrian/platform.
        let mut stage = match hw {
            "track" => 0,
            "path" | "bridleway" => 1,
            "footway" | "pedestrian" | "platform" => 2,
            _ => 3,
        };
        if stage == 0 {
            allowed = allowed || w.tag("bicycle").is_none();
            stage = 1;
        }
        if stage == 1 {
            if let Some(s) = surf {
                speed = speed.max(if allowed { s } else { s * 0.7 });
            }
            stage = 2;
        }
        if stage == 2 {
            if designated {
                speed = speed.max(18.0);
            } else if allowed {
                speed = speed.max(12.0);
            }
        }
        if is(w, "service", "parking_aisle") && !designated {
            speed = speed.min(8.0);
        }
        let smooth = smoothness_factor(w.tag("smoothness")) * speed;
        speed = match surf {
            Some(s) => MIN_SPEED.max(s.min(speed).min(smooth)),
            None => MIN_SPEED.max(smooth),
        };
    }
    let fwd = maxspeed(w, false).map_or(speed, |m| speed.min(m));
    let bwd = maxspeed(w, true).map_or(speed, |m| speed.min(m));
    (fwd, bwd)
}

/// Whether the map keeps a lane kind for each direction of travel. Off, a way
/// has one kind, the better of its two directions.
pub const INFRA_DIRECTIONS_IN_MAP: bool = true;

/// The way as a whole, where the direction of travel isn't known: the better
/// of its two directions.
pub fn bike_infra(w: &(impl Tags + ?Sized)) -> u8 {
    let (along, against) = bike_infra_directions(w);
    along.max(against)
}

/// What a rider has going along the way as drawn, and going against it.
/// Each side is judged on its own tags and carries the directions `serves`
/// says; a direction takes its best side, so a track on the left and paint on
/// the right of a two-way street is protected one way and paint the other.
pub fn bike_infra_directions(w: &(impl Tags + ?Sized)) -> (u8, u8) {
    const NOT_FOR_BIKES: &[&str] = &["no", "dismount", "private"];
    let hw = w.tag("highway").unwrap_or("");
    let bicycle = w.tag("bicycle").unwrap_or("");
    if hw == "cycleway" || (matches!(hw, "path" | "footway" | "pedestrian" | "track" | "bridleway") && bicycle == "designated") {
        let access = w.tag("access").unwrap_or("");
        if NOT_FOR_BIKES.contains(&bicycle) || (NOT_FOR_BIKES.contains(&access) && !matches!(bicycle, "yes" | "designated" | "permissive")) {
            return (INFRA_NONE, INFRA_NONE);
        }
        return (INFRA_PATH, INFRA_PATH);
    }
    if hw == "path" && bicycle == "yes" {
        return (INFRA_PATH, INFRA_PATH);
    }
    let (mut along, mut against) = (INFRA_NONE, INFRA_NONE);
    for side in [Side::Right, Side::Left] {
        let Some(kind) = side_infra(w, side) else { continue };
        let (fwd, back) = serves(w, side);
        if fwd {
            along = along.max(kind);
        }
        if back {
            against = against.max(kind);
        }
    }
    // A bike street is shared at least.
    let shared = if is(w, "bicycle_road", "yes") || is(w, "cyclestreet", "yes") {
        INFRA_SHARROW
    } else {
        INFRA_NONE
    };
    (along.max(shared), against.max(shared))
}

/// Which directions the street's own tracks (exact `track`, the value
/// GraphHopper's priority credits) carry: (along, against), by `serves`.
fn track_directions(w: &(impl Tags + ?Sized)) -> (bool, bool) {
    let mut out = (false, false);
    for side in [Side::Right, Side::Left] {
        if side_value(w, side) == "track" {
            let (fwd, back) = serves(w, side);
            out = (out.0 || fwd, out.1 || back);
        }
    }
    out
}

/// A track that carries only one direction of travel: GraphHopper's
/// priority credits it to the whole way, so the way's priority is worked
/// out without it, and the direction it protects gets it back as it's
/// searched (`INFRA_TRACK_HELD`).
fn track_held(w: &(impl Tags + ?Sized)) -> bool {
    let (along, against) = track_directions(w);
    along != against
}

/// The way's tags with its tracks left out of the street's own cycleway keys.
struct WithoutTracks<'a, W: Tags + ?Sized>(&'a W);
impl<W: Tags + ?Sized> WithoutTracks<'_, W> {
    fn hides(k: &str, v: &str) -> bool {
        v == "track" && matches!(k, "cycleway" | "cycleway:left" | "cycleway:right" | "cycleway:both")
    }
}
impl<W: Tags + ?Sized> Tags for WithoutTracks<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        self.0.tag(k).filter(|v| !Self::hides(k, v))
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.0.each(&mut |k, v| {
            if !Self::hides(k, v) {
                f(k, v)
            }
        })
    }
    fn drives_on_left(&self) -> bool {
        self.0.drives_on_left()
    }
    fn one_way_tracks(&self) -> TrackHabit {
        self.0.one_way_tracks()
    }
}

/// GraphHopper's bike priority for the way as stored: without a track that
/// carries only one direction (`track_held`).
pub fn stored_bike_priority(w: &(impl Tags + ?Sized)) -> f32 {
    if INFRA_DIRECTIONS_IN_MAP && track_held(w) {
        bike_priority(&WithoutTracks(w))
    } else {
        bike_priority(w)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Side {
    Left,
    Right,
}

impl Side {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    const fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    const fn cycleway(self) -> &'static str {
        match self {
            Self::Left => "cycleway:left",
            Self::Right => "cycleway:right",
        }
    }

    const fn oneway(self) -> &'static str {
        match self {
            Self::Left => "cycleway:left:oneway",
            Self::Right => "cycleway:right:oneway",
        }
    }

    const fn lane(self) -> &'static str {
        match self {
            Self::Left => "cycleway:left:lane",
            Self::Right => "cycleway:right:lane",
        }
    }
}

/// The most specific facility direction, shared by classification and access.
fn side_oneway(w: &(impl Tags + ?Sized), side: Side) -> Option<&str> {
    w.tag(side.oneway())
        .or_else(|| w.tag("cycleway:both:oneway"))
        .or_else(|| w.tag("cycleway:oneway"))
}

/// Which directions a side's lane carries: (along the way as drawn, against
/// it). On a two-way street the near side (the right, or the left where
/// traffic drives on the left) carries travel along the way and the far side
/// travel against it. On a one-way, sides carry the flow, except `opposite_*`
/// and a lone track where bikes may ride both ways: by country habit, that
/// track carries its side's direction or both.
/// A side's explicit `:oneway` wins; `no` means both directions.
fn serves(w: &(impl Tags + ?Sized), side: Side) -> (bool, bool) {
    const ONEWAY: &[&str] = &["yes", "1", "true"];
    match side_oneway(w, side) {
        Some("no") => return (true, true),
        Some("-1") => return (false, true),
        Some(v) if ONEWAY.contains(&v) => return (true, false),
        _ => {}
    }
    // A roundabout with no `oneway` runs one way, as its riding permission does.
    let oneway = w.tag("oneway").unwrap_or(if is_roundabout(w) { "yes" } else { "" });
    let flow = if ONEWAY.contains(&oneway) {
        (true, false)
    } else if oneway == "-1" {
        (false, true)
    } else {
        // A two-way street with no :oneway on the side: a one-sided track is
        // two-way when nothing is painted or built opposite; with a lane
        // opposite, each side carries the traffic beside it. A painted lane
        // carries the traffic beside it. A cycleway drawn as its own way
        // opposite (`separate`) counts as a facility on that side too.
        const OPPOSITE: &[&str] = &["track", "opposite_track", "lane", "opposite_lane", "buffered_lane", "separate"];
        let other = side.other();
        if side_value(w, side) == "track" && !OPPOSITE.contains(&side_value(w, other)) {
            return (true, true);
        }
        let near = if w.drives_on_left() { Side::Left } else { Side::Right };
        return if side == near { (true, false) } else { (false, true) };
    };
    // Lone tracks on streets open to bikes both ways follow the local
    // mapping habit: two-way ciclovías, or each side's own direction.
    const OPPOSITE: &[&str] = &[
        "track",
        "opposite_track",
        "lane",
        "opposite_lane",
        "buffered_lane",
        "separate",
        "opposite",
        "share_busway",
        "opposite_share_busway",
    ];
    let other = side.other();
    if side_value(w, side) == "track" && !OPPOSITE.contains(&side_value(w, other)) && bike_directions(w) == (true, true) {
        if w.one_way_tracks() == TrackHabit::TwoWay {
            return (true, true);
        }
        let near = if w.drives_on_left() != flow.1 { Side::Left } else { Side::Right };
        return if side == near { flow } else { (flow.1, flow.0) };
    }
    if side_value(w, side).starts_with("opposite") {
        (flow.1, flow.0)
    } else {
        flow
    }
}

/// What one side of the street has: its own key, else `both`, else the plain key.
fn side_value(w: &(impl Tags + ?Sized), side: Side) -> &str {
    w.tag(side.cycleway())
        .or_else(|| w.tag("cycleway:both"))
        .or_else(|| w.tag("cycleway"))
        .unwrap_or("")
}

/// What one side of the street has: its own key, else `both`, else the plain key.
fn side_infra(w: &(impl Tags + ?Sized), side: Side) -> Option<u8> {
    match side_value(w, side) {
        "track" | "opposite_track" => Some(INFRA_PROTECTED),
        "lane" | "opposite_lane" | "buffered_lane" => {
            // The side's own marking, else both sides', else the plain key's.
            let marking = w.tag(side.lane()).or_else(|| w.tag("cycleway:both:lane")).or_else(|| w.tag("cycleway:lane"));
            Some(if marking == Some("pictogram") {
                INFRA_SHARROW
            } else if separated(w, side) {
                INFRA_PROTECTED
            } else {
                INFRA_PAINT
            })
        }
        "shared_lane" | "share_busway" | "opposite_share_busway" => Some(INFRA_SHARROW),
        _ => None,
    }
}

/// Something physical between that side's lane and the traffic, however the
/// separation is tagged. Paint, a buffer or studs don't count.
fn separated(w: &(impl Tags + ?Sized), side: Side) -> bool {
    const BARRIERS: &[&str] = &[
        "kerb",
        "separation_kerb",
        "bollard",
        "flex_post",
        "vertical_panel",
        "planter",
        "jersey_barrier",
        "guard_rail",
        "fence",
        "railing",
        "wall",
        "hedge",
        "structure",
        "parking_lane",
        "grass_verge",
        "tree_row",
        "ditch",
        "bump",
        "curb",
        "greenery",
    ];
    // What the side's own keys say, else both sides', else the keys that
    // name no side: a side's `separation=no` isn't overruled by a general one.
    let (mut own, mut both, mut all) = (None, None, None);
    w.each(&mut |k, v| {
        let mut parts = k.split(':');
        if parts.next() != Some("cycleway") {
            return;
        }
        let Some(second) = parts.next() else { return };
        if second != "separation" && !parts.any(|p| p == "separation") {
            return;
        }
        let place = match second {
            p if p == side.as_str() => &mut own,
            "both" => &mut both,
            "right" | "left" => return,
            _ => &mut all,
        };
        let physical = v.split(';').any(|x| BARRIERS.contains(&x.trim()));
        *place = Some(place.unwrap_or(false) || physical);
    });
    own.or(both).or(all).unwrap_or(false)
}

/// A permission to ride leaves surface, smoothness and posted speeds alone.
struct OpenBike<'a, W: Tags + ?Sized>(&'a W);
impl<W: Tags + ?Sized> Tags for OpenBike<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        if k == "bicycle" && !is_bike_designated(self.0) {
            Some("yes")
        } else {
            self.0.tag(k)
        }
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.0.each(f)
    }
    fn drives_on_left(&self) -> bool {
        self.0.drives_on_left()
    }
    fn one_way_tracks(&self) -> TrackHabit {
        self.0.one_way_tracks()
    }
}

pub fn riding_speed(w: &(impl Tags + ?Sized), network: bool) -> (f32, f32) {
    bike_speed(&OpenBike(w), network)
}

fn alleycat_flags(w: &(impl Tags + ?Sized)) -> u8 {
    let hw = w.tag("highway").unwrap_or("");
    let service = hw == "service";
    let private = has(w, "access", &["private"]) || has(w, "bicycle", &["private"]);
    let closed = hw == "motorway"
        || hw == "motorway_link"
        || (is(w, "motorroad", "yes") && !bike_way_access(w))
        || (service && is(w, "service", "driveway"))
        || (!service && (is(w, "access", "no") || (private && !bike_way_access(w))))
        || (!bike_way_access(w) && foot_access(w).is_none() && !(service && private));
    if closed {
        // Reuse liberty bits only where no bike, walker (including pushing),
        // or Alleycat can ever travel. W3_CLOSED alone does not deny bikes.
        let direction = if matches!(hw, "motorway" | "motorway_link") && !bike_way_access(w) && foot_access(w).is_none() {
            match w.tag("oneway") {
                Some("yes" | "1" | "true") => W3_WRONG_BWD,
                Some("-1" | "reverse") => W3_WRONG_FWD,
                _ => 0,
            }
        } else {
            0
        };
        return W3_CLOSED | direction;
    }
    let mut flags = 0;
    if service && private {
        flags |= W3_PRIVATE;
    }
    if service && is(w, "service", "alley") && !private && !has(w, "access", BIKE_RESTRICTED) {
        flags |= W3_ALLEY;
    }
    let sidewalk = w.tag("footway").or(w.tag("cycleway")).or(w.tag("path")) == Some("sidewalk");
    if (matches!(hw, "footway" | "path" | "platform") || (hw == "cycleway" && sidewalk))
        && (!bike_way_access(w) || !has(w, "bicycle", INTENDED) || is(w, "bicycle", "dismount"))
    {
        // Only bicycle=no opens a refusal; other restricted uses stay closed.
        if bike_way_access(w) || is(w, "bicycle", "no") {
            flags |= W3_FOOTWAY;
        }
    }
    if hw == "pedestrian" && (bike_way_access(w) || is(w, "bicycle", "no")) {
        flags |= W3_PEDESTRIAN;
    }
    let (fwd, bwd) = bike_directions(w);
    if !fwd {
        flags |= W3_WRONG_FWD;
    }
    if !bwd {
        flags |= W3_WRONG_BWD;
    }
    flags
}

// ---------------------------------------------------------------- what the graph keeps
fn sac_rank(v: &str) -> u8 {
    match v {
        "hiking" => 1,
        "mountain_hiking" => 2,
        "demanding_mountain_hiking" => 3,
        "alpine_hiking" => 4,
        "demanding_alpine_hiking" => 5,
        "difficult_alpine_hiking" => 6,
        _ => 0,
    }
}

fn smoothness_rank(v: &str) -> u8 {
    match v {
        "excellent" => 1,
        "good" => 2,
        "intermediate" => 3,
        "bad" => 4,
        "very_bad" => 5,
        "horrible" => 6,
        "very_horrible" => 7,
        "impassable" => 8,
        _ => 9,
    }
}

/// The name a step tells: the way's own, else its bridge's (`bridge:name`), so
/// a path over a named bridge isn't a bare "Turn slight left".
pub fn street_name(w: &(impl Tags + ?Sized)) -> &str {
    match w.tag("name").map(str::trim) {
        Some(n) if !n.is_empty() => n,
        _ => w.tag("bridge:name").unwrap_or("").trim(),
    }
}

/// A ferry, or a shuttle train, as GraphHopper sees one (FerrySpeedCalculator.isFerry).
pub fn is_ferry(w: &(impl Tags + ?Sized)) -> bool {
    (is(w, "route", "ferry") && !is(w, "ferry", "no")) || (is(w, "route", "shuttle_train") && !is(w, "shuttle_train", "no"))
}

/// A duration tag in seconds, as GraphHopper reads one (OSMReaderUtility.parseDuration):
/// "PT1H30M" (ISO 8601), "1:30", "1:30:15", or minutes ("45").
pub fn parse_duration(v: &str) -> Option<u32> {
    let v = v.trim();
    if let Some(rest) = v.strip_prefix('P') {
        // Days, then hours, minutes and seconds after the T.
        let (days, time) = rest.split_once('T').unwrap_or((rest, ""));
        let mut secs = 0.0_f64;
        if let Some(n) = days.strip_suffix('D') {
            let d = n.parse::<f64>().ok()?;
            if !d.is_finite() || d < 0.0 {
                return None;
            }
            secs += d * 86_400.0;
        } else if !days.is_empty() {
            return None;
        }
        let mut num = String::new();
        for c in time.chars() {
            if c.is_ascii_digit() || c == '.' {
                num.push(c);
                continue;
            }
            let n: f64 = num.parse().ok()?;
            secs += n * match c {
                'H' => 3600.0,
                'M' => 60.0,
                'S' => 1.0,
                _ => return None,
            };
            num.clear();
        }
        if !secs.is_finite() || secs < 0.0 || secs > f64::from(u32::MAX) {
            return None;
        }
        return Some(secs as u32);
    }
    let parts: Vec<&str> = v.split(':').collect();
    match parts.as_slice() {
        [m] => m.parse::<u32>().ok()?.checked_mul(60),
        [h, m] => {
            let hs = h.parse::<u32>().ok()?.checked_mul(3600)?;
            let ms = m.parse::<u32>().ok()?.checked_mul(60)?;
            hs.checked_add(ms)
        }
        [h, m, s] => {
            let hs = h.parse::<u32>().ok()?.checked_mul(3600)?;
            let ms = m.parse::<u32>().ok()?.checked_mul(60)?;
            let secs = s.get(..2.min(s.len()))?.parse::<u32>().ok()?;
            hs.checked_add(ms)?.checked_add(secs)
        }
        _ => None,
    }
}

/// A ferry's facts. GraphHopper lets bikes on when neither bicycle nor foot
/// is tagged, or bicycle allows it, and walkers unless foot says no. Its
/// speed comes from its duration and length, so the duration (seconds, NaN
/// when untagged) is kept in bike_speed_fwd and bike_speed_bwd.
fn ferry_info(w: &(impl Tags + ?Sized), osm_id: i64, string_id: &mut impl FnMut(&str) -> u32) -> Option<(WayInfo, (f32, f32))> {
    if !is_ferry(w) {
        return None;
    }
    // The most specific key tagged decides, as OSM's access rules and
    // GraphHopper's first-value lookup have it: bicycle=yes over vehicle=no
    // (Hong Kong's Star Ferry), foot=yes over access=no.
    let restricted = |keys: &[&str], values: &[&str]| keys.iter().find_map(|k| w.tag(k)).is_some_and(|v| values.contains(&v));
    let bike_tag = w.tag("bicycle");
    let bike = ((bike_tag.is_none() && w.tag("foot").is_none()) || bike_tag.is_some_and(|v| INTENDED.contains(&v)))
        && !restricted(&["bicycle", "vehicle", "access"], BIKE_RESTRICTED);
    let foot = w.tag("foot").is_none_or(|v| INTENDED.contains(&v)) && !restricted(&["foot", "access"], FOOT_RESTRICTED);
    if !bike && !foot && !crate::car::car_way(w) {
        return None;
    }
    let secs = w.tag("duration").and_then(parse_duration).filter(|&s| s > 0).map_or(f32::NAN, |s| s as f32);
    let mut flags = W_FERRY;
    if bike {
        flags |= W_BIKE | W_BIKE_FWD | W_BIKE_BWD;
    }
    if foot {
        flags |= W_FOOT;
    }
    let info = WayInfo {
        osm_id,
        name: string_id(w.tag("name").unwrap_or("").trim()),
        ref_: string_id(w.tag("ref").unwrap_or("").trim()),
        surface: string_id(""),
        maxspeed_fwd: f32::NAN,
        maxspeed_bwd: f32::NAN,
        // GraphHopper's bike priority for a ferry: SLIGHT_AVOID.
        bike_priority: if bike { SLIGHT_AVOID as f32 / 10.0 } else { 0.0 },
        bike_speed_fwd: secs,
        bike_speed_bwd: secs,
        road_class: RoadClass::Other as u8,
        link: 0,
        lanes: 0,
        bike_net: 0,
        foot_net: 0,
        flags,
        flags2: 0,
        infra: INFRA_NONE,
        level: QUIET,
        mtb: 0,
        sac: 0,
        smoothness: 0,
        foot: if foot { FOOT_FWD | FOOT_BWD } else { 0 },
        foot_priority: if foot { UNCHANGED as u8 } else { 0 },
        max_width: NO_WIDTH,
        flags3: if !bike && !foot { W3_CLOSED } else { 0 },
    };
    Some((info, (secs, secs)))
}

/// What a way is, once, shared by all its stretches: None when neither a
/// bike nor a walker may use it, except private service roads for Alleycat
/// and car-only roads retained as junction arms.
/// Names, refs and surfaces become ids through
/// `string_id`.
///
/// The route networks a way is on come from relations, which a file lists
/// after its ways, so they're left at none here and filled in once the
/// relations are read. GraphHopper's bike speed is the one fact that depends
/// on them, so it comes back a second time: as it is on a bike network.
pub fn way_info(w: &(impl Tags + ?Sized), osm_id: i64, string_id: &mut impl FnMut(&str) -> u32) -> Option<(WayInfo, (f32, f32))> {
    // Construction on an ordinary highway can mean work beside an open road.
    if has(w, "highway", &["construction", "proposed"]) {
        return None;
    }
    let Some(hw) = w.tag("highway") else {
        return ferry_info(w, osm_id, string_id);
    };
    let bike = bike_way_access(w);
    let foot_dirs = foot_access(w);
    let foot = foot_dirs.is_some();
    let flags3 = alleycat_flags(w);
    // Keep ways only a car may use too,
    // closed to everyone else, as a country's closed trunks are kept.
    if !bike && !foot && flags3 & W3_PRIVATE == 0 && !crate::car::car_way(w) {
        return None;
    }
    let (rc, link) = RoadClass::from_highway(hw);
    let (bf, bb) = if bike { bike_directions(w) } else { (false, false) };
    let msf = maxspeed(w, false);
    let msb = maxspeed(w, true);
    let lanes = lanes(w);
    let (sf, sb) = bike_speed(w, false);
    let posted = match (msf, msb) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let mut flags = 0u8;
    if bike {
        flags |= W_BIKE;
        if bf {
            flags |= W_BIKE_FWD;
        }
        if bb {
            flags |= W_BIKE_BWD;
        }
    }
    if foot {
        flags |= W_FOOT;
    }
    if is_roundabout(w) {
        flags |= W_ROUNDABOUT;
    }
    let yes = |k: &str| w.tag(k).is_some_and(|v| v != "no");
    if yes("tunnel") || w.tag("covered") == Some("yes") {
        flags |= W_TUNNEL;
    }
    if yes("bridge") {
        flags |= W_BRIDGE;
    }
    let mut flags2 = 0u8;
    match w.tag("footway").or(w.tag("cycleway")).or(w.tag("path")) {
        Some("sidewalk") => flags2 |= W2_SIDEWALK,
        Some("crossing") => flags2 |= W2_CROSSING,
        _ => {}
    }
    if let Some(c) = w.tag("crossing") {
        flags2 |= W2_CROSSING;
        match c {
            "traffic_signals" => flags2 |= W2_CROSSING_SIGNALS | W2_CROSSING_MARKED,
            "marked" | "zebra" | "uncontrolled" => flags2 |= W2_CROSSING_MARKED,
            "unmarked" | "no" => flags2 |= W2_CROSSING_UNMARKED,
            _ => {}
        }
    }
    if w.tag("crossing:signals") == Some("yes") {
        flags2 |= W2_CROSSING_SIGNALS;
    }
    if w.tag("lit").is_some_and(|v| v != "no") {
        flags2 |= W2_LIT;
    }
    if w.tag("area") == Some("yes") {
        flags2 |= W2_AREA;
    }
    let mtb = w
        .tag("mtb:scale")
        .and_then(|v| v.trim_end_matches(['+', '-']).parse::<u8>().ok())
        .map_or(0, |v| v.min(14) + 1);
    let info = WayInfo {
        osm_id,
        name: string_id(street_name(w)),
        ref_: string_id(w.tag("ref").unwrap_or("").trim()),
        surface: string_id(w.tag("surface").unwrap_or("")),
        maxspeed_fwd: msf.unwrap_or(f32::NAN),
        maxspeed_bwd: msb.unwrap_or(f32::NAN),
        bike_priority: if bike || flags3 & (W3_PRIVATE | W3_FOOTWAY | W3_PEDESTRIAN | W3_ALLEY) != 0 {
            stored_bike_priority(w)
        } else {
            0.0
        },
        bike_speed_fwd: sf,
        bike_speed_bwd: sb,
        road_class: rc as u8,
        link: link as u8,
        lanes: lanes.unwrap_or(0),
        bike_net: 0,
        foot_net: 0,
        flags,
        flags2,
        infra: if INFRA_DIRECTIONS_IN_MAP {
            let (along, against) = bike_infra_directions(w);
            let held = if track_held(w) { INFRA_TRACK_HELD } else { 0 };
            INFRA_BY_DIRECTION | held | along | (against << 3)
        } else {
            bike_infra(w)
        },
        level: traffic_level(rc, link, posted, traffic_lanes(w)),
        mtb,
        sac: w.tag("sac_scale").map_or(0, sac_rank),
        smoothness: w.tag("smoothness").map_or(0, smoothness_rank),
        foot: foot_dirs.map_or(0, |(f, b)| if f { FOOT_FWD } else { 0 } | if b { FOOT_BWD } else { 0 }),
        foot_priority: if foot { foot_priority(w) } else { 0 },
        max_width: max_width_dm(w),
        flags3,
    };
    Some((info, bike_speed(w, true)))
}

/// Access conditions are evaluated once, before building the network and its
/// snapping islands. Alleycat cannot lift a dated closure.
pub fn way_info_on(
    w: &(impl Tags + ?Sized),
    osm_id: i64,
    date: crate::conditional::Date,
    string_id: &mut impl FnMut(&str) -> u32,
) -> Option<(WayInfo, (f32, f32))> {
    use crate::conditional::{KEYS, override_for};
    if !KEYS.iter().any(|k| w.tag(k).is_some()) {
        return way_info(w, osm_id, string_id);
    }
    struct Access<'a, W: Tags + ?Sized> {
        tags: &'a W,
        bike: Option<&'a str>,
        foot: Option<&'a str>,
    }
    impl<W: Tags + ?Sized> Tags for Access<'_, W> {
        fn tag(&self, k: &str) -> Option<&str> {
            match k {
                "bicycle" => self.bike.or_else(|| self.tags.tag(k)),
                "foot" => self.foot.or_else(|| self.tags.tag(k)),
                _ => self.tags.tag(k),
            }
        }
        fn each(&self, f: &mut dyn FnMut(&str, &str)) {
            self.tags.each(f);
        }
        fn drives_on_left(&self) -> bool {
            self.tags.drives_on_left()
        }
        fn one_way_tracks(&self) -> TrackHabit {
            self.tags.one_way_tracks()
        }
    }
    let access = Access {
        tags: w,
        bike: override_for(w, date, false),
        foot: override_for(w, date, true),
    };
    let (mut info, speeds) = way_info(&access, osm_id, string_id)?;
    info.flags2 |= sidewinder_core::graph::W2_CONDITIONAL;
    if access.bike.is_some_and(|v| BIKE_RESTRICTED.contains(&v) || v == "permit") {
        info.flags &= !(W_BIKE | W_BIKE_FWD | W_BIKE_BWD);
        info.flags3 |= W3_CLOSED;
    }
    if access.foot.is_some_and(|v| FOOT_RESTRICTED.contains(&v) || v == "permit") {
        info.flags &= !W_FOOT;
        info.foot = 0;
    }
    // A private road stays for Alleycat, unless the date closes it to bikes too.
    if !info.has(W_BIKE | W_FOOT) && (info.flags3 & W3_PRIVATE == 0 || info.flags3 & W3_CLOSED != 0) {
        if !crate::car::car_way(w) {
            return None;
        }
        info.flags3 = (info.flags3 & !W3_PRIVATE) | W3_CLOSED;
        info.bike_priority = 0.0;
        info.foot_priority = 0;
    }
    Some((info, speeds))
}

// ---------------------------------------------------------------- private streets for riders
/// Highways whose `private` access a rider's ends-only rule lifts: streets.
/// Service roads stay Alleycat's (as before), driveways and tracks out.
const PRIVATE_STREETS: &[&str] = &[
    "residential",
    "unclassified",
    "living_street",
    "road",
    "tertiary",
    "tertiary_link",
    "secondary",
    "secondary_link",
    "primary",
    "primary_link",
];

/// What `private` reads as once lifted: neither a restriction nor a
/// permission, so each access chain falls through to its defaults.
const LIFTED: &str = "private (lifted at a trip's ends)";

/// A way's tags with `access`, `bicycle` and `foot` of exactly `private`
/// lifted. Directional keys, `vehicle` and conditions stay as tagged.
struct PrivateLifted<'a, W: Tags + ?Sized>(&'a W);
impl<W: Tags + ?Sized> PrivateLifted<'_, W> {
    fn lift<'v>(k: &str, v: &'v str) -> &'v str {
        if matches!(k, "access" | "bicycle" | "foot") && v.trim() == "private" {
            LIFTED
        } else {
            v
        }
    }
}
impl<W: Tags + ?Sized> Tags for PrivateLifted<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        self.0.tag(k).map(|v| Self::lift(k, v))
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.0.each(&mut |k, v| f(k, Self::lift(k, v)))
    }
    fn drives_on_left(&self) -> bool {
        self.0.drives_on_left()
    }
    fn one_way_tracks(&self) -> TrackHabit {
        self.0.one_way_tracks()
    }
}

/// A street's rider facts with its `private` access lifted, for the modes
/// whose only bar it is: the deciding value of the bike's access chain
/// (`bike_way_access`), or of the foot's (`foot_access`). `bicycle=no` or
/// `foot=no` keeps it closed to that mode, and so does a dated closure in
/// force. `info` is the way as kept, which stays closed to those modes.
/// `destination`, `customers` and `residents` were open already.
pub fn rider_way_in(
    w: &(impl Tags + ?Sized),
    osm_id: i64,
    date: crate::conditional::Date,
    rules: Rules,
    info: &WayInfo,
) -> Option<sidewinder_core::rider_ends::RiderWay> {
    use sidewinder_core::rider_ends::{RIDER_BIKE, RIDER_FOOT, RiderWay};
    let bike_closed = !info.has(W_BIKE);
    let foot_closed = !info.has(W_FOOT) && info.foot == 0;
    if (!bike_closed && !foot_closed) || !w.tag("highway").is_some_and(|h| PRIVATE_STREETS.contains(&h)) {
        return None;
    }
    if !["access", "bicycle", "foot"].iter().any(|k| w.tag(k).is_some_and(|v| v.trim() == "private")) {
        return None;
    }
    let (opened, _) = way_info_in(&PrivateLifted(w), osm_id, date, rules, &mut |_| 0)?;
    let bike = bike_closed && opened.has(W_BIKE) && opened.has(W_BIKE_FWD | W_BIKE_BWD);
    let foot = foot_closed && opened.has(W_FOOT) && opened.foot != 0;
    if !bike && !foot {
        return None;
    }
    let mut r = RiderWay::default();
    if bike {
        r.modes |= RIDER_BIKE;
        r.flags |= opened.flags & (W_BIKE | W_BIKE_FWD | W_BIKE_BWD);
        r.bike_priority = opened.bike_priority;
        r.flags3 = (opened.flags3 & !W3_CLOSED) | W3_PRIVATE;
    }
    if foot {
        r.modes |= RIDER_FOOT;
        r.flags |= W_FOOT;
        r.foot = opened.foot;
        r.foot_priority = opened.foot_priority;
    }
    Some(r)
}

// ---------------------------------------------------------------- country rules
/// The rules of the country a way is in (`countries.rs`): which side traffic
/// drives on, and the access a way has when its tags don't say. The default is
/// right-hand traffic and GraphHopper's access.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rules {
    pub left_hand: bool,
    pub defaults: Defaults,
    pub one_way_tracks: TrackHabit,
}

/// Which direction a rider has protection on a lone, undirected track beside
/// a one-way street open to bikes both ways: its side's, or both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackHabit {
    #[default]
    BySide,
    TwoWay,
}

/// National access defaults where they differ from GraphHopper's, from the
/// OSM wiki's per-country tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Defaults {
    /// GraphHopper's, as in the US.
    #[default]
    Standard,
    /// England and Wales's public rights of way (`designation`): a public
    /// footpath is closed to bikes, pushing included; bridleways and byways
    /// may be ridden.
    EnglandWales,
    /// Japan: a `highway=cycleway` is for bikes only.
    Japan,
    /// A trunk is an expressway, closed to bikes and walkers (Austria,
    /// Belgium, Croatia, Denmark, France, Hungary, Slovakia, Switzerland).
    TrunkClosed,
    /// Anyone may ride on a footpath (most of Australia): an unsigned footway
    /// off the street (not a sidewalk) is ridden at a bike's pace rather than
    /// pushed, though it's no more wanted than before (its priority and Calm's
    /// footway factor stand).
    FootpathRiding,
}

impl Rules {
    pub fn is_default(&self) -> bool {
        *self == Rules::default()
    }
}

/// A way's tags with its country's defaults filled in where the way says
/// nothing for itself.
struct Implied<'a, W: Tags + ?Sized> {
    tags: &'a W,
    left_hand: bool,
    one_way_tracks: TrackHabit,
    bicycle: Option<&'static str>,
    foot: Option<&'static str>,
}

impl<'a, W: Tags + ?Sized> Implied<'a, W> {
    fn new(tags: &'a W, rules: Rules) -> Self {
        let w = tags;
        let hw = w.tag("highway").unwrap_or("");
        let untagged = |k: &str| w.tag(k).is_none();
        let (bicycle, foot) = match rules.defaults {
            Defaults::Standard => (None, None),
            Defaults::EnglandWales => match w.tag("designation") {
                Some("public_footpath") => (Some("no"), None),
                Some("public_bridleway" | "restricted_byway" | "byway_open_to_all_traffic") if untagged("access") => (Some("yes"), None),
                _ => (None, None),
            },
            Defaults::Japan => (None, (hw == "cycleway" && untagged("access")).then_some("no")),
            Defaults::FootpathRiding => (None, None),
            Defaults::TrunkClosed => {
                let trunk = matches!(hw, "trunk" | "trunk_link") && untagged("access");
                // A lane or a sidewalk says the road isn't an expressway, for that traveller.
                let lane = side_infra(w, Side::Right).is_some() || side_infra(w, Side::Left).is_some();
                let sidewalk = sidewalks(w).contains(&Sidewalk::OnRoad);
                ((trunk && !lane).then_some("no"), (trunk && !sidewalk).then_some("no"))
            }
        };
        Implied {
            tags,
            left_hand: rules.left_hand,
            one_way_tracks: rules.one_way_tracks,
            bicycle: bicycle.filter(|_| untagged("bicycle")),
            foot: foot.filter(|_| untagged("foot")),
        }
    }
}

impl<W: Tags + ?Sized> Tags for Implied<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        match k {
            "bicycle" => self.tags.tag(k).or(self.bicycle),
            "foot" => self.tags.tag(k).or(self.foot),
            _ => self.tags.tag(k),
        }
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.tags.each(f);
        if let Some(v) = self.bicycle {
            f("bicycle", v);
        }
        if let Some(v) = self.foot {
            f("foot", v);
        }
    }
    fn drives_on_left(&self) -> bool {
        self.left_hand
    }
    fn one_way_tracks(&self) -> TrackHabit {
        self.one_way_tracks
    }
}

/// What a way is, under its country's rules: `way_info_on` with the
/// country's access defaults filled in, lanes read for its side of the road,
/// and `W3_LEFT_HAND` where it drives on the left. Under the default rules
/// it is `way_info_on` exactly.
pub fn way_info_in(
    w: &(impl Tags + ?Sized),
    osm_id: i64,
    date: crate::conditional::Date,
    rules: Rules,
    string_id: &mut impl FnMut(&str) -> u32,
) -> Option<(WayInfo, (f32, f32))> {
    if rules.is_default() {
        return way_info_on(w, osm_id, date, string_id);
    }
    let implied = Implied::new(w, rules);
    let (mut info, mut speeds) = way_info_on(&implied, osm_id, date, string_id)?;
    if rules.left_hand {
        info.flags3 |= W3_LEFT_HAND;
    }
    // Where anyone may ride on a footpath, an unsigned one is ridden at the
    // pace a footway with bicycle=yes gets, not pushed; nothing else changes.
    if rules.defaults == Defaults::FootpathRiding && rides_footpath(w) {
        (info.bike_speed_fwd, info.bike_speed_bwd) = bike_speed(&OpenBike(&implied), false);
        speeds = bike_speed(&OpenBike(&implied), true);
    }
    Some((info, speeds))
}

/// A footway that says nothing of bikes or access, and isn't a sidewalk: a
/// path through a park or a cut-through. A sidewalk is ridden legally too,
/// but riding along one isn't what any profile wants (Explore rode sidewalks for
/// 15% of the way with them in), so it stays pushed and the road beside it is
/// the way, as before.
fn rides_footpath(w: &(impl Tags + ?Sized)) -> bool {
    is(w, "highway", "footway") && !is(w, "footway", "sidewalk") && w.tag("bicycle").is_none() && w.tag("access").is_none() && w.tag("vehicle").is_none()
}

/// Transient facility facts until route-network membership is known.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BuildFacility {
    pub facts: sidewinder_core::graph::FacilityFacts,
    pub network_speed: f32,
    pub riding: [f32; 2],
}

#[derive(Clone, Copy)]
enum FacilityFact {
    Surface,
    Smoothness,
    Width,
}

impl FacilityFact {
    const fn keys(self, side: Side) -> (&'static str, &'static str, &'static str) {
        match (side, self) {
            (Side::Left, Self::Surface) => ("cycleway:left:surface", "cycleway:both:surface", "cycleway:surface"),
            (Side::Right, Self::Surface) => ("cycleway:right:surface", "cycleway:both:surface", "cycleway:surface"),
            (Side::Left, Self::Smoothness) => ("cycleway:left:smoothness", "cycleway:both:smoothness", "cycleway:smoothness"),
            (Side::Right, Self::Smoothness) => ("cycleway:right:smoothness", "cycleway:both:smoothness", "cycleway:smoothness"),
            (Side::Left, Self::Width) => ("cycleway:left:width", "cycleway:both:width", "cycleway:width"),
            (Side::Right, Self::Width) => ("cycleway:right:width", "cycleway:both:width", "cycleway:width"),
        }
    }
}

/// A facility's own key, else both sides', else the plain cycleway key.
fn side_fact(w: &(impl Tags + ?Sized), side: Side, fact: FacilityFact) -> Option<&str> {
    let (own, both, plain) = fact.keys(side);
    w.tag(own).or_else(|| w.tag(both)).or_else(|| w.tag(plain))
}

/// Replace only mapped facility facts. A width replaces the road's entire
/// width chain, including maxwidth; missing facts keep the road's defaults.
struct OnFacility<'a, W: Tags + ?Sized> {
    road: &'a W,
    surface: Option<&'a str>,
    smoothness: Option<&'a str>,
    width: Option<&'a str>,
}
impl<W: Tags + ?Sized> Tags for OnFacility<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        match k {
            "surface" => self.surface.or_else(|| self.road.tag(k)),
            "smoothness" => self.smoothness.or_else(|| self.road.tag(k)),
            "maxwidth" | "maxwidth:physical" if self.width.is_some() => None,
            "width" => self.width.or_else(|| self.road.tag(k)),
            _ => self.road.tag(k),
        }
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        self.road.each(&mut |k, v| {
            if !matches!(k, "surface" | "smoothness" | "width" | "maxwidth" | "maxwidth:physical") {
                f(k, v);
            }
        });
        for k in ["surface", "smoothness", "width", "maxwidth", "maxwidth:physical"] {
            if let Some(v) = self.tag(k) {
                f(k, v);
            }
        }
    }
    fn drives_on_left(&self) -> bool {
        self.road.drives_on_left()
    }
    fn one_way_tracks(&self) -> TrackHabit {
        self.road.one_way_tracks()
    }
}

pub(crate) fn facility_facts_in(
    w: &(impl Tags + ?Sized),
    date: crate::conditional::Date,
    rules: Rules,
    string_id: &mut impl FnMut(&str) -> u32,
) -> [Option<BuildFacility>; 2] {
    // Most ways have none. Do not allocate keys or classify their sides again.
    let mut own = false;
    w.each(&mut |k, _| {
        own |= k.starts_with("cycleway:") && [":surface", ":smoothness", ":width"].iter().any(|s| k.ends_with(s));
    });
    if !own {
        return [None, None];
    }
    let implied = Implied::new(w, rules);
    let kinds = bike_infra_directions(&implied);
    std::array::from_fn(|direction| {
        let best = if direction == 0 { kinds.0 } else { kinds.1 };
        if !matches!(best, INFRA_PAINT | INFRA_PROTECTED) {
            return None;
        }
        // Among equally classified facilities, use the kerb on the rider's
        // traffic side first. Never borrow facts from a lesser or unused side.
        let near = if rules.left_hand != (direction == 1) { Side::Left } else { Side::Right };
        let far = near.other();
        let side = [near, far].into_iter().find(|&side| {
            let serves = serves(&implied, side);
            side_infra(&implied, side) == Some(best) && if direction == 0 { serves.0 } else { serves.1 }
        })?;
        let surface = side_fact(w, side, FacilityFact::Surface);
        let smoothness = side_fact(w, side, FacilityFact::Smoothness);
        let width = side_fact(w, side, FacilityFact::Width);
        if surface.is_none() && smoothness.is_none() && width.is_none() {
            return None;
        }
        let facility = OnFacility {
            road: w,
            surface,
            smoothness,
            width,
        };
        let (info, network) = way_info_in(&facility, 0, date, rules, string_id)?;
        let select = |s: (f32, f32)| if direction == 0 { s.0 } else { s.1 };
        Some(BuildFacility {
            facts: sidewinder_core::graph::FacilityFacts {
                way: 0,
                surface: info.surface,
                speed: select((info.bike_speed_fwd, info.bike_speed_bwd)),
                smoothness: info.smoothness,
                max_width: info.max_width,
                against: direction as u8,
                _pad: 0,
            },
            network_speed: select(network),
            riding: [
                select(riding_speed_in(&facility, rules, false)),
                select(riding_speed_in(&facility, rules, true)),
            ],
        })
    })
}

/// `riding_speed` under the country's rules.
pub fn riding_speed_in(w: &(impl Tags + ?Sized), rules: Rules, network: bool) -> (f32, f32) {
    riding_speed(&Implied::new(w, rules), network)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osm::RawWay;

    fn way(tags: &[(&str, &str)]) -> RawWay {
        RawWay {
            id: 1,
            nodes: vec![1, 2],
            tags: tags.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    // These inputs need different rider permissions. The way as kept
    // stays closed to riders; the rider facts beside it (`rider_way_in`) tell them apart.
    #[test]
    fn private_street_access_provenance_is_in_the_rider_facts_not_the_way() {
        let resident = way(&[("highway", "residential"), ("access", "private")]);
        let forbidden = way(&[("highway", "residential"), ("access", "private"), ("bicycle", "no"), ("foot", "no")]);
        let a = way_info(&resident, 1, &mut |_| 0).unwrap().0;
        let b = way_info(&forbidden, 1, &mut |_| 0).unwrap().0;
        assert_eq!(bytemuck::bytes_of(&a), bytemuck::bytes_of(&b));
        assert_eq!(crate::car::facts(&resident), crate::car::facts(&forbidden));
        assert!(a.has3(W3_CLOSED));
        assert!(!a.has(W_BIKE | W_FOOT));
        let date = crate::conditional::Date::today();
        let r = rider_way_in(&resident, 1, date, Rules::default(), &a).unwrap();
        assert_eq!(r.modes, sidewinder_core::rider_ends::RIDER_BIKE | sidewinder_core::rider_ends::RIDER_FOOT);
        assert_eq!(r.flags, W_BIKE | W_BIKE_FWD | W_BIKE_BWD | W_FOOT);
        assert_eq!(r.foot, FOOT_FWD | FOOT_BWD);
        assert!(r.bike_priority > 0.0 && r.foot_priority > 0);
        assert_eq!(r.flags3, W3_PRIVATE);
        assert!(rider_way_in(&forbidden, 1, date, Rules::default(), &b).is_none());
    }

    #[test]
    fn only_a_streets_private_access_is_lifted_for_riders() {
        use sidewinder_core::rider_ends::{RIDER_BIKE, RIDER_FOOT};
        let date = crate::conditional::Date::from_unix(1_792_381_175).unwrap();
        let modes = |t: &[(&str, &str)]| {
            let w = way(t);
            let (info, _) = way_info_on(&w, 1, date, &mut |_| 0)?;
            rider_way_in(&w, 1, date, Rules::default(), &info).map(|r| r.modes)
        };
        let street = [("highway", "residential"), ("access", "private")];
        assert_eq!(modes(&street), Some(RIDER_BIKE | RIDER_FOOT));
        // bicycle=no or foot=no keeps the street closed to that mode.
        assert_eq!(modes(&[street[0], street[1], ("bicycle", "no")]), Some(RIDER_FOOT));
        assert_eq!(modes(&[street[0], street[1], ("foot", "no")]), Some(RIDER_BIKE));
        assert_eq!(modes(&[street[0], ("bicycle", "private")]), Some(RIDER_BIKE), "foot was open");
        assert_eq!(modes(&[street[0], ("access", "private"), ("foot", "yes")]), Some(RIDER_BIKE));
        assert_eq!(
            modes(&[("highway", "unclassified"), ("access", "private"), ("oneway", "yes")]),
            Some(RIDER_BIKE | RIDER_FOOT)
        );
        // Open to riders already, and left exactly so.
        for v in ["destination", "customers", "residents"] {
            assert_eq!(modes(&[street[0], ("access", v)]), None, "{v}");
        }
        // Service roads stay Alleycat's, driveways and tracks out; access=no stays closed.
        assert_eq!(modes(&[("highway", "service"), ("access", "private")]), None);
        assert_eq!(modes(&[("highway", "service"), ("service", "driveway"), ("access", "private")]), None);
        assert_eq!(modes(&[("highway", "track"), ("access", "private"), ("motor_vehicle", "yes")]), None);
        assert_eq!(modes(&[street[0], ("access", "no")]), None);
        // A dated closure in force stays closed, by bike and on foot.
        let closed = [street[0], street[1], ("access:conditional", "no @ (2026 Oct 01-2026 Dec 31)")];
        assert_eq!(modes(&closed), None);
        let lifted = [street[0], street[1], ("access:conditional", "no @ (2025 Oct 01-2025 Dec 31)")];
        assert_eq!(modes(&lifted), Some(RIDER_BIKE | RIDER_FOOT), "a closure past doesn't apply");
    }

    #[test]
    fn alleycat_keeps_only_its_extra_ways() {
        let info = |t: &[(&str, &str)]| way_info(&way(t), 1, &mut |_| 0).map(|x| x.0);
        assert_eq!(size_of::<WayInfo>(), 56);
        for key in ["access", "bicycle"] {
            let private = info(&[("highway", "service"), (key, "private"), ("foot", "no")]).unwrap();
            assert!(private.has3(W3_PRIVATE));
            assert!(!private.has(W_BIKE | W_FOOT));
            assert_eq!(private.foot, 0);
            assert!(private.bike_priority > 0.0);
            assert!(info(&[("highway", "service"), ("service", "driveway"), (key, "private"), ("foot", "no")]).is_none());
        }
        for (tags, flag) in [
            (vec![("highway", "service"), ("service", "alley")], W3_ALLEY),
            (vec![("highway", "footway"), ("bicycle", "no")], W3_FOOTWAY),
            (vec![("highway", "path"), ("bicycle", "dismount")], W3_FOOTWAY),
            (vec![("highway", "pedestrian")], W3_PEDESTRIAN),
            (vec![("highway", "residential"), ("oneway", "-1")], W3_WRONG_FWD),
            (vec![("highway", "residential"), ("oneway", "yes")], W3_WRONG_BWD),
        ] {
            assert!(info(&tags).unwrap().has3(flag), "{tags:?}");
        }
        for tags in [
            vec![("highway", "footway"), ("access", "no"), ("foot", "yes")],
            vec![("highway", "path"), ("access", "private"), ("foot", "yes")],
            vec![("highway", "service"), ("service", "driveway")],
            vec![("highway", "motorway"), ("bicycle", "yes")],
        ] {
            assert!(info(&tags).unwrap().has3(W3_CLOSED), "{tags:?}");
        }
        assert!(info(&[("highway", "footway"), ("bicycle", "no"), ("foot", "no")]).is_none());
        assert!(!info(&[("highway", "footway"), ("bicycle", "yes")]).unwrap().has3(W3_FOOTWAY));
        assert!(!info(&[("highway", "steps")]).unwrap().has3(W3_FOOTWAY));
        assert!(
            !info(&[("highway", "path"), ("access", "private"), ("bicycle", "yes")]).unwrap().has3(W3_CLOSED),
            "explicit bike permission stays open, as in Direct"
        );
        assert!(
            info(&[("highway", "cycleway"), ("cycleway", "sidewalk"), ("bicycle", "no")])
                .unwrap()
                .has3(W3_FOOTWAY)
        );
    }

    #[test]
    fn alleycat_rides_at_the_open_roads_speed() {
        for hw in ["footway", "path", "pedestrian", "service", "residential"] {
            let t = way(&[
                ("highway", hw),
                ("bicycle", "dismount"),
                ("surface", "gravel"),
                ("smoothness", "bad"),
                ("maxspeed:backward", "5"),
            ]);
            let open = way(&[
                ("highway", hw),
                ("bicycle", "yes"),
                ("surface", "gravel"),
                ("smoothness", "bad"),
                ("maxspeed:backward", "5"),
            ]);
            assert_eq!(bike_speed(&t, false), (4.0, 4.0));
            for network in [false, true] {
                assert_eq!(riding_speed(&t, network), bike_speed(&open, network));
            }
        }
        assert_eq!(riding_speed(&way(&[("highway", "footway")]), false), (12.0, 12.0));
        assert_eq!(riding_speed(&way(&[("highway", "service"), ("access", "private")]), false), (18.0, 18.0));
    }

    #[test]
    fn a_nameless_bridge_takes_its_bridge_name() {
        let bridge = [("highway", "cycleway"), ("bridge", "yes"), ("bridge:name", "Gordie Howe International Bridge")];
        assert_eq!(street_name(&way(&bridge)), "Gordie Howe International Bridge");
        assert_eq!(
            street_name(&way(&[("name", "Jefferson Avenue"), ("bridge:name", "Some Bridge")])),
            "Jefferson Avenue"
        );
        assert_eq!(street_name(&way(&[("name", " "), ("bridge:name", "Some Bridge")])), "Some Bridge");
        assert_eq!(street_name(&way(&[("highway", "footway")])), "");
    }

    #[test]
    fn foot_access_like_graphhopper() {
        let acc = |tags: &[(&str, &str)]| foot_access(&way(tags));
        assert_eq!(acc(&[("highway", "footway")]), Some((true, true)));
        assert_eq!(acc(&[("highway", "trunk")]), Some((true, true)), "allowed, though at the lowest priority");
        assert_eq!(acc(&[("highway", "motorway")]), None);
        assert_eq!(
            acc(&[("highway", "motorway"), ("sidewalk", "right")]),
            Some((true, true)),
            "a sidewalk opens it"
        );
        assert_eq!(acc(&[("highway", "corridor")]), None);
        assert_eq!(acc(&[("highway", "corridor"), ("foot", "yes")]), Some((true, true)), "an allowing tag wins");
        assert_eq!(acc(&[("highway", "residential"), ("access", "private")]), None);
        assert_eq!(acc(&[("highway", "residential"), ("access", "private"), ("foot", "yes")]), Some((true, true)));
        assert_eq!(
            acc(&[("highway", "footway"), ("foot", "no;yes")]),
            Some((true, true)),
            "any allowing value wins"
        );
        assert_eq!(acc(&[("highway", "steps"), ("oneway", "yes")]), Some((true, false)));
        assert_eq!(
            acc(&[("highway", "residential"), ("oneway", "yes")]),
            Some((true, true)),
            "oneway is for vehicles"
        );
        assert_eq!(acc(&[("highway", "footway"), ("oneway:foot", "-1")]), Some((false, true)));
        // Sidewinder, not GraphHopper: a footway's oneway is for its walkers.
        assert_eq!(acc(&[("highway", "footway"), ("oneway", "yes")]), Some((true, false)));
        assert_eq!(acc(&[("highway", "footway"), ("oneway", "-1")]), Some((false, true)));
        assert_eq!(acc(&[("highway", "steps"), ("oneway", "-1")]), Some((false, true)));
        assert_eq!(acc(&[("highway", "footway"), ("oneway", "yes"), ("oneway:foot", "no")]), Some((true, true)));
        assert_eq!(
            acc(&[("highway", "path"), ("oneway", "yes")]),
            Some((true, true)),
            "a path's oneway is often a mountain bike's"
        );
        assert_eq!(
            acc(&[("highway", "pedestrian"), ("oneway", "yes")]),
            Some((true, true)),
            "a pedestrian street's is its deliveries'"
        );
        assert_eq!(acc(&[("highway", "cycleway"), ("oneway", "yes")]), Some((true, true)));
        assert_eq!(acc(&[("highway", "residential"), ("motorroad", "yes")]), None);
        assert_eq!(acc(&[("highway", "via_ferrata")]), None);
    }

    /// Freeze plain sidewalk values alongside side-qualified tags.
    #[test]
    fn plain_sidewalk_access_and_priority_are_unchanged() {
        // (tags, priority with yes/unknown, priority with no/none/separate)
        type Context<'a> = (&'a [(&'a str, &'a str)], i32, i32);
        let contexts: &[Context<'_>] = &[
            (&[("highway", "primary")], AVOID, BAD),
            (&[("highway", "secondary")], AVOID, BAD),
            (&[("highway", "trunk")], BAD, REACH_DESTINATION),
            (&[("highway", "tertiary")], UNCHANGED, AVOID),
            (&[("highway", "unclassified")], UNCHANGED, AVOID),
            (&[("highway", "unclassified"), ("maxspeed", "80")], AVOID, BAD),
            (&[("highway", "primary"), ("maxspeed", "15")], PREFER, PREFER),
            (&[("highway", "residential")], PREFER, PREFER),
            (&[("highway", "residential"), ("tunnel", "yes")], UNCHANGED, AVOID),
            (&[("highway", "primary"), ("foot", "designated")], PREFER, PREFER),
            (&[("highway", "primary"), ("foot", "use_sidepath")], VERY_BAD, VERY_BAD),
            (&[("highway", "primary"), ("bicycle", "designated")], SLIGHT_AVOID, SLIGHT_AVOID),
        ];
        for value in [
            None,
            Some("yes"),
            Some("both"),
            Some("left"),
            Some("right"),
            Some("no"),
            Some("none"),
            Some("separate"),
            Some("unknown"),
            Some(""),
        ] {
            for &(context, ordinary, missing) in contexts {
                let mut tags = context.to_vec();
                if let Some(v) = value {
                    tags.push(("sidewalk", v));
                }
                let expected = if matches!(value, Some("no" | "none" | "separate")) {
                    missing
                } else {
                    ordinary
                };
                assert_eq!(foot_priority(&way(&tags)), expected as u8, "{tags:?}");
            }
            for highway in ["motorway", "corridor", "via_ferrata", "primary", "residential"] {
                for permission in [None, Some("no"), Some("yes")] {
                    let mut tags = vec![("highway", highway)];
                    if let Some(v) = value {
                        tags.push(("sidewalk", v));
                    }
                    if let Some(v) = permission {
                        tags.push(("foot", v));
                    }
                    let allowed = highway != "via_ferrata"
                        && permission.map_or_else(
                            || matches!(highway, "primary" | "residential") || matches!(value, Some("yes" | "both" | "left" | "right")),
                            |v| v == "yes",
                        );
                    assert_eq!(foot_access(&way(&tags)), allowed.then_some((true, true)), "{tags:?}");
                }
            }
        }
    }

    #[test]
    fn sidewalks_resolve_each_side_before_both_and_plain() {
        let cases: &[(&[(&str, &str)], &str)] = &[
            (&[("sidewalk:both", "yes")], "yes"),
            (&[("sidewalk:both", "no")], "no"),
            (&[("sidewalk:both", "none")], "none"),
            (&[("sidewalk:both", "separate")], "separate"),
            (&[("sidewalk:left", "yes")], "left"),
            (&[("sidewalk:right", "yes")], "right"),
            (&[("sidewalk:right", "separate")], "separate"),
            (&[("sidewalk:left", "no")], "no"),
            (&[("sidewalk:left", "separate"), ("sidewalk:right", "yes")], "right"),
            (&[("sidewalk:left", "no"), ("sidewalk:right", "yes")], "right"),
            (&[("sidewalk", "no"), ("sidewalk:both", "yes")], "both"),
            (&[("sidewalk", "both"), ("sidewalk:both", "separate")], "separate"),
            (&[("sidewalk:both", "no"), ("sidewalk:right", "yes")], "right"),
            (&[("sidewalk:both", "yes"), ("sidewalk:left", "no"), ("sidewalk:right", "separate")], "no"),
            (&[("sidewalk", "right"), ("sidewalk:right", "no")], "no"),
            (&[("sidewalk", "left"), ("sidewalk:right", "no")], "left"),
            (&[("sidewalk", "no"), ("sidewalk:both", "unknown")], "unknown"),
        ];
        for &(sides, plain) in cases {
            for highway in ["primary", "trunk", "unclassified", "residential", "motorway"] {
                let mut tags = vec![("highway", highway), ("tunnel", "yes")];
                tags.extend_from_slice(sides);
                let equivalent = way(&[("highway", highway), ("tunnel", "yes"), ("sidewalk", plain)]);
                assert_eq!(foot_priority(&way(&tags)), foot_priority(&equivalent), "priority: {tags:?}");
                assert_eq!(foot_access(&way(&tags)), foot_access(&equivalent), "access: {tags:?}");
                tags.push(("foot", "no"));
                assert_eq!(foot_access(&way(&tags)), None, "sidewalks do not override foot=no");
            }
        }
    }

    #[test]
    fn foot_priority_like_graphhopper() {
        let pr = |tags: &[(&str, &str)]| foot_priority(&way(tags));
        assert_eq!(pr(&[("highway", "footway")]), PREFER as u8);
        assert_eq!(pr(&[("highway", "residential")]), PREFER as u8);
        assert_eq!(pr(&[("highway", "primary")]), AVOID as u8, "BAD, twice better for having sidewalks");
        assert_eq!(pr(&[("highway", "primary"), ("sidewalk", "no")]), BAD as u8);
        assert_eq!(pr(&[("highway", "trunk")]), BAD as u8);
        assert_eq!(pr(&[("highway", "trunk"), ("sidewalk", "separate")]), REACH_DESTINATION as u8);
        assert_eq!(pr(&[("highway", "tertiary")]), UNCHANGED as u8);
        assert_eq!(pr(&[("highway", "unclassified")]), UNCHANGED as u8);
        assert_eq!(pr(&[("highway", "unclassified"), ("maxspeed", "15")]), PREFER as u8);
        assert_eq!(pr(&[("highway", "unclassified"), ("maxspeed", "55 mph")]), AVOID as u8);
        assert_eq!(pr(&[("highway", "unclassified"), ("sidewalk", "none")]), AVOID as u8);
        assert_eq!(pr(&[("highway", "footway"), ("tunnel", "yes")]), UNCHANGED as u8);
        assert_eq!(pr(&[("highway", "footway"), ("bicycle", "designated")]), SLIGHT_AVOID as u8);
        assert_eq!(pr(&[("highway", "path"), ("bicycle", "designated"), ("foot", "designated")]), PREFER as u8);
        assert_eq!(pr(&[("highway", "secondary"), ("foot", "use_sidepath")]), VERY_BAD as u8);
    }

    #[test]
    fn ferries_like_graphhopper() {
        let info = |tags: &[(&str, &str)]| way_info(&way(tags), 1, &mut |_| 0).map(|(w, _)| w);
        let ferry = info(&[("route", "ferry"), ("name", "Coronado Ferry"), ("duration", "00:15")]).unwrap();
        assert!(ferry.has(W_FERRY) && ferry.has(W_BIKE) && ferry.has(W_FOOT));
        assert_eq!(ferry.bike_speed_fwd, 900.0, "its duration, for the speed");
        assert_eq!(ferry.bike_priority, 0.9, "SLIGHT_AVOID for bikes");
        let walkers_only = info(&[("route", "ferry"), ("foot", "yes")]).unwrap();
        assert!(
            !walkers_only.has(W_BIKE) && walkers_only.has(W_FOOT),
            "a foot tag without a bicycle one keeps bikes off"
        );
        // The most specific key decides.
        assert!(info(&[("route", "ferry"), ("access", "no")]).is_none());
        assert!(info(&[("route", "ferry"), ("bicycle", "yes"), ("access", "no")]).unwrap().has(W_BIKE));
        let star_ferry = info(&[
            ("route", "ferry"),
            ("bicycle", "yes"),
            ("foot", "yes"),
            ("vehicle", "no"),
            ("motor_vehicle", "no"),
        ])
        .unwrap();
        assert!(star_ferry.has(W_BIKE) && star_ferry.has(W_FOOT), "bicycle=yes over vehicle=no");
        let no_bikes = info(&[("route", "ferry"), ("vehicle", "no")]).unwrap();
        assert!(!no_bikes.has(W_BIKE) && no_bikes.has(W_FOOT));
        assert!(info(&[("route", "ferry"), ("foot", "yes"), ("access", "no")]).unwrap().has(W_FOOT));
        assert!(info(&[("route", "ferry"), ("ferry", "no")]).is_none());
        assert!(info(&[("route", "bus")]).is_none());
        assert!(info(&[("route", "ferry"), ("duration", "nonsense")]).unwrap().bike_speed_fwd.is_nan());
    }

    #[test]
    fn durations_like_graphhopper() {
        assert_eq!(parse_duration("45"), Some(2700));
        assert_eq!(parse_duration("1:30"), Some(5400));
        assert_eq!(parse_duration("00:15:00"), Some(900));
        assert_eq!(parse_duration("00:20:30"), Some(1230));
        assert_eq!(parse_duration("PT1H30M"), Some(5400));
        assert_eq!(parse_duration("PT20M"), Some(1200));
        assert_eq!(parse_duration("P1DT1H"), Some(90000));
        assert_eq!(parse_duration("soon"), None);
        // Overflowing or malformed durations return None cleanly instead of wrapping or panicking.
        assert_eq!(parse_duration("99999999:00:00"), None);
        assert_eq!(parse_duration("100000000:00"), None);
        assert_eq!(parse_duration("PT99999999H"), None);
        assert_eq!(parse_duration("P999999D"), None);
        assert_eq!(parse_duration("P-1D"), None);
        assert_eq!(parse_duration("4294967295"), None);
        assert_eq!(parse_duration("1193046:28:15"), Some(u32::MAX));
        assert_eq!(parse_duration("1193046:28:16"), None);
        assert_eq!(parse_duration("1193046:29:00"), None);
    }

    #[test]
    fn widths_like_graphhopper() {
        let wd = |tags: &[(&str, &str)]| max_width_dm(&way(tags));
        assert_eq!(wd(&[("width", "1.5")]), 15);
        assert_eq!(wd(&[("maxwidth", "2 m"), ("width", "5")]), 20, "maxwidth first");
        assert_eq!(wd(&[("maxwidth", "6'6\"")]), 20);
        assert_eq!(wd(&[("width", "250 cm")]), 25);
        assert_eq!(wd(&[("width", "~2")]), 16);
        assert_eq!(wd(&[("width", "3 ft")]), 9);
        assert_eq!(wd(&[("width", "15")]), NO_WIDTH, "12.7 m and up reads as infinite");
        assert_eq!(wd(&[("width", "1,5")]), NO_WIDTH, "no decimal commas");
        assert_eq!(wd(&[("width", "narrow")]), NO_WIDTH);
        assert_eq!(wd(&[]), NO_WIDTH);
    }

    #[test]
    fn speeds_parse_like_graphhopper() {
        assert!((parse_speed("25 mph", "residential").unwrap() - 40.234).abs() < 0.01);
        assert_eq!(parse_speed("50", "residential"), Some(50.0));
        assert_eq!(parse_speed("none", "residential"), None, "none only counts on fast roads");
        assert_eq!(parse_speed("none", "motorway"), Some(150.0));
        assert_eq!(parse_speed("walk", "living_street"), Some(6.0));
        assert_eq!(parse_speed("signals", "primary"), None);
        assert_eq!(parse_speed("30;40", "secondary"), Some(30.0));
    }

    #[test]
    fn national_default_speeds_by_their_codes() {
        let sp = |v| default_speed(v, &way(&[("highway", "secondary")]), false);
        assert_eq!(sp("DE:urban"), Some(50.0));
        assert_eq!(sp("DE:rural"), Some(100.0));
        assert!((sp("GB:nsl_single").unwrap() - 96.56).abs() < 0.01, "60 mph");
        assert!((sp("GB:nsl_dual").unwrap() - 112.65).abs() < 0.01, "70 mph");
        assert!((sp("GB:nsl_restricted").unwrap() - 48.28).abs() < 0.01, "30 mph");
        assert_eq!(sp("FR:rural"), Some(80.0));
        assert_eq!(sp("RU:urban"), Some(60.0));
        assert_eq!(sp("JP:express"), Some(100.0));
        assert_eq!(sp("BE-VLG:rural"), Some(70.0), "a subdivision's own");
        assert_eq!(sp("CA:ON:urban"), Some(50.0), "Canada writes the province second");
        assert_eq!(sp("de:urban"), Some(50.0));
        assert_eq!(sp("DE:zone30"), Some(30.0));
        assert_eq!(sp("DE:zone:30"), Some(30.0));
        assert_eq!(sp("DE:30"), Some(30.0));
        assert!((sp("GB:zone20").unwrap() - 32.19).abs() < 0.01, "Britain's zones are in mph");
        assert_eq!(sp("DE:zone"), None);
        assert_eq!(sp("DE:living_street"), Some(6.0), "walking pace");
        assert_eq!(sp("DE:bicycle_road"), Some(30.0));
        assert_eq!(sp("DE:motorway"), None, "no limit on a German motorway");
        assert_eq!(sp("XX:urban"), None);
        assert_eq!(sp("DE:sign"), None);
        assert_eq!(sp("urban"), None);
        assert_eq!(sp("ÄÖ:urban"), None);
        let ms = |tags: &[(&str, &str)]| maxspeed(&way(tags), false);
        assert_eq!(ms(&[("highway", "secondary"), ("maxspeed", "DE:rural")]), Some(100.0));
        assert_eq!(
            ms(&[("highway", "secondary"), ("maxspeed", "70"), ("source:maxspeed", "DE:rural")]),
            Some(70.0),
            "a number wins"
        );
        assert_eq!(ms(&[("highway", "residential"), ("source:maxspeed", "DE:urban")]), Some(50.0));
        assert_eq!(
            ms(&[("highway", "residential"), ("maxspeed:type", "GB:nsl_restricted")]).map(f32::round),
            Some(48.0)
        );
        assert_eq!(ms(&[("highway", "residential"), ("zone:maxspeed", "DE:30")]), Some(30.0));
        assert_eq!(ms(&[("highway", "residential")]), None, "no speed stays unknown");
        assert_eq!(
            default_speed("DE:motorway", &way(&[("highway", "motorway")]), false),
            Some(150.0),
            "unrestricted German motorway parses as 150 km/h on motorways"
        );
        assert!((sp("US:rural").unwrap() - 88.51).abs() < 0.02, "55 mph");
        assert!((sp("US:motorway").unwrap() - 104.61).abs() < 0.02, "65 mph");
        assert!((sp("US:zone25").unwrap() - 40.23).abs() < 0.02, "US zones are in mph");
    }

    #[test]
    fn custom_default_speeds_tsv_overrides_and_extends_statutory_table() {
        let tsv = "\
# Custom overrides
DE\turban\t40
DE\tzone30\t22
DE\twalk\t8
XX\turban\t45
XX\trural\t85
YY\turban\t35 MPH
";
        let custom = DefaultSpeeds::parse_tsv(tsv).unwrap();
        assert_eq!(custom.len(), 6);
        let w = way(&[("highway", "secondary")]);
        assert_eq!(default_speed_with("DE:urban", &w, false, Some(&custom)), Some(40.0));
        assert_eq!(default_speed_with("DE:zone30", &w, false, Some(&custom)), Some(22.0));
        assert_eq!(default_speed_with("DE:zone:30", &w, false, Some(&custom)), Some(22.0));
        assert_eq!(default_speed_with("DE:ZONE:30", &w, false, Some(&custom)), Some(22.0));
        assert_eq!(default_speed_with("DE:walk", &w, false, Some(&custom)), Some(8.0));
        assert_eq!(default_speed_with("DE:rural", &w, false, Some(&custom)), Some(100.0), "falls back to statutory");
        assert_eq!(default_speed_with("XX:urban", &w, false, Some(&custom)), Some(45.0));
        assert_eq!(default_speed_with("XX:rural", &w, false, Some(&custom)), Some(85.0));
        assert!((default_speed_with("YY:zone20", &w, false, Some(&custom)).unwrap() - 32.19).abs() < 0.02);
        assert!((default_speed_with("YY:ZONE:20", &w, false, Some(&custom)).unwrap() - 32.19).abs() < 0.02);
        assert_eq!(default_speed_with("DE:ZONE:30", &w, false, None), Some(30.0));
        // Reject != 3 columns and invalid speeds at load time.
        assert!(DefaultSpeeds::parse_tsv("BAD_LINE_ONLY_TWO\tCOLS\n").is_err());
        assert!(DefaultSpeeds::parse_tsv("DE\turban\t50\textra\n").is_err());
        assert!(DefaultSpeeds::parse_tsv("DE\turban\t50\t\n").is_err());
        assert!(DefaultSpeeds::parse_tsv("DE\t\t50\n").is_err());
        let bad_speed = DefaultSpeeds::parse_tsv("DE\turban\tnot_a_speed\n").unwrap_err().to_string();
        assert!(bad_speed.contains("line 1") && bad_speed.contains("not_a_speed"), "{bad_speed}");
        assert!(DefaultSpeeds::parse_tsv("DE\turban\t0\n").is_err());
        assert!(DefaultSpeeds::parse_tsv("DE\turban\t-20\n").is_err());
        assert!(DefaultSpeeds::parse_tsv("DE\turban\tnone\n").is_err());
        assert!(DefaultSpeeds::parse_tsv("DE\trural\tnone\n").is_err());
        assert!(DefaultSpeeds::parse_tsv("DE\tmotorway\tnone\n").is_ok());

        // Custom entry returning None from parse_speed for a road class falls through to statutory defaults.
        let none_motorway = DefaultSpeeds::parse_tsv("DE\tmotorway\tnone\n").unwrap();
        let secondary = way(&[("highway", "secondary")]);
        assert_eq!(default_speed_with("DE:express", &secondary, false, Some(&none_motorway)), Some(100.0));
        assert_eq!(default_speed_with("DE:motorway", &secondary, false, Some(&none_motorway)), None);
        assert_eq!(
            default_speed_with("DE:motorway", &way(&[("highway", "motorway")]), false, Some(&none_motorway)),
            Some(150.0)
        );
    }

    #[test]
    fn spanish_urban_speed_uses_layout_and_numeric_limits_win() {
        let ms = |tags: &[(&str, &str)], backward| maxspeed(&way(tags), backward);
        // Barcelona way 76352951: three lanes in one direction.
        for flow in ["yes", "true", "1", "-1"] {
            let tags = [("highway", "tertiary"), ("maxspeed:type", "ES:urban"), ("lanes", "3"), ("oneway", flow)];
            assert_eq!(ms(&tags, false), Some(50.0));
            assert_eq!(ms(&tags, true), Some(50.0));
        }
        for (lanes, expected) in [("1", 30.0), ("2", 30.0), ("3", 30.0), ("4", 50.0), ("6", 50.0), ("unknown", 30.0)] {
            assert_eq!(
                ms(&[("highway", "tertiary"), ("maxspeed", "ES:urban"), ("lanes", lanes)], false),
                Some(expected)
            );
        }
        for highway in ["living_street", "pedestrian"] {
            assert_eq!(ms(&[("highway", highway), ("source:maxspeed", "ES:urban")], false), Some(20.0));
            assert_eq!(
                ms(&[("highway", highway), ("maxspeed", "10"), ("maxspeed:type", "ES:urban")], false),
                Some(10.0)
            );
        }
        let tags = [
            ("highway", "tertiary"),
            ("maxspeed", "ES:urban"),
            ("lanes", "3"),
            ("lanes:forward", "2"),
            ("lanes:backward", "1"),
        ];
        assert_eq!(ms(&tags, false), Some(50.0));
        assert_eq!(ms(&tags, true), Some(30.0));
        assert_eq!(ms(&[("maxspeed", "ES:urban"), ("lanes", "3"), ("lanes:backward", "1")], false), Some(50.0));
        assert_eq!(ms(&[("maxspeed", "ES:urban"), ("lanes", "4"), ("lanes:both_ways", "1")], false), Some(30.0));
        assert_eq!(ms(&[("maxspeed", "ES:urban"), ("lanes", "2"), ("junction", "roundabout")], false), Some(50.0));
        assert_eq!(
            ms(&[("maxspeed", "ES:urban"), ("lanes", "2"), ("junction", "roundabout"), ("oneway", "no")], false),
            Some(30.0)
        );
        // No speed or no sidewalk does not prove a single-platform street.
        assert_eq!(
            ms(&[("highway", "tertiary"), ("zone:maxspeed", " es : URBAN "), ("sidewalk", "no")], false),
            Some(30.0)
        );
        assert_eq!(ms(&[("highway", "living_street")], false), None);
        let tags = [
            ("highway", "tertiary"),
            ("maxspeed", "40"),
            ("maxspeed:forward", "ES:urban"),
            ("maxspeed:backward", "25"),
            ("lanes", "4"),
        ];
        assert_eq!(ms(&tags, false), Some(40.0), "a posted number wins over a named default");
        assert_eq!(ms(&tags, true), Some(25.0), "directional posted numbers still win");
    }

    #[test]
    fn oneways_for_bikes() {
        assert_eq!(bike_directions(&way(&[("highway", "residential")])), (true, true));
        assert_eq!(bike_directions(&way(&[("highway", "residential"), ("oneway", "yes")])), (true, false));
        assert_eq!(bike_directions(&way(&[("highway", "residential"), ("oneway", "-1")])), (false, true));
        assert_eq!(
            bike_directions(&way(&[("highway", "residential"), ("oneway", "yes"), ("oneway:bicycle", "no")])),
            (true, true)
        );
        assert_eq!(
            bike_directions(&way(&[("highway", "residential"), ("oneway", "yes"), ("cycleway", "opposite_lane")])),
            (true, true)
        );
        assert_eq!(bike_directions(&way(&[("highway", "residential"), ("junction", "roundabout")])), (true, false));
    }

    #[test]
    fn bike_access() {
        assert!(bike_way_access(&way(&[("highway", "residential")])));
        assert!(!bike_way_access(&way(&[("highway", "motorway")])));
        assert!(!bike_way_access(&way(&[("highway", "residential"), ("access", "private")])));
        assert!(bike_way_access(&way(&[("highway", "residential"), ("access", "private"), ("bicycle", "yes")])));
        // A cycleway is for bikes unless it's closed, generally or to bikes,
        // with nothing opening it to bikes.
        assert!(bike_way_access(&way(&[("highway", "cycleway")])));
        assert!(!bike_way_access(&way(&[("highway", "cycleway"), ("access", "no")])));
        assert!(!bike_way_access(&way(&[("highway", "cycleway"), ("access", "private")])));
        assert!(bike_way_access(&way(&[("highway", "cycleway"), ("access", "no"), ("bicycle", "designated")])));
        assert!(bike_way_access(&way(&[("highway", "cycleway"), ("access", "destination")])));
        assert!(!bike_way_access(&way(&[("highway", "cycleway"), ("bicycle", "no")])));
    }

    #[test]
    fn graphhopper_bike_priorities() {
        let p = |t: &[(&str, &str)]| bike_priority(&way(t));
        assert_eq!(p(&[("highway", "residential")]), 1.1);
        assert_eq!(p(&[("highway", "tertiary")]), 1.0);
        assert_eq!(p(&[("highway", "secondary")]), 0.8);
        assert_eq!(p(&[("highway", "primary")]), 0.5);
        assert_eq!(p(&[("highway", "trunk")]), 0.1);
        assert_eq!(p(&[("highway", "cycleway")]), 1.3);
        assert_eq!(p(&[("highway", "cycleway"), ("foot", "designated")]), 1.2);
        assert_eq!(p(&[("highway", "footway")]), 0.9);
        assert_eq!(p(&[("highway", "footway"), ("bicycle", "yes")]), 1.2);
        assert_eq!(p(&[("highway", "steps")]), 0.5);
        assert_eq!(p(&[("highway", "secondary"), ("cycleway", "lane")]), 0.9, "a bike lane is one step better");
        assert_eq!(p(&[("highway", "primary"), ("cycleway", "track")]), 1.3);
        assert_eq!(
            p(&[("highway", "residential"), ("maxspeed", "80")]),
            1.0,
            "fast side streets lose the preference"
        );
        assert_eq!(
            p(&[("highway", "tertiary"), ("maxspeed", "20")]),
            1.1,
            "streets posted 30 km/h or less are preferred"
        );
        assert_eq!(p(&[("highway", "tertiary"), ("maxspeed", "25 mph")]), 1.0, "25 mph is 40 km/h: not slow enough");
    }

    #[test]
    fn graphhopper_bike_speeds() {
        assert_eq!(bike_speed(&way(&[("highway", "residential")]), false), (18.0, 18.0));
        assert_eq!(bike_speed(&way(&[("highway", "footway")]), false), (6.0, 6.0));
        assert_eq!(bike_speed(&way(&[("highway", "footway"), ("bicycle", "designated")]), false), (18.0, 18.0));
        assert_eq!(bike_speed(&way(&[("highway", "residential"), ("surface", "gravel")]), false), (12.0, 12.0));
        assert_eq!(bike_speed(&way(&[("highway", "living_street"), ("maxspeed", "10")]), false), (10.0, 10.0));
    }

    #[test]
    fn how_busy_a_street_is() {
        assert_eq!(
            traffic_level(RoadClass::Secondary, false, None, None),
            BUSY,
            "a secondary with no posted speed stays busy"
        );
        assert_eq!(
            traffic_level(RoadClass::Secondary, false, Some(40.2), None),
            MODERATE,
            "25 mph takes half a point off"
        );
        assert_eq!(traffic_level(RoadClass::Tertiary, false, Some(56.3), None), BUSY, "35 mph adds a point");
        assert_eq!(traffic_level(RoadClass::Tertiary, false, None, Some(4)), BUSY);
        assert_eq!(traffic_level(RoadClass::Residential, false, None, None), QUIET);
        assert_eq!(traffic_level(RoadClass::Primary, false, None, None), BUSY);
        // Lanes count per direction: two lanes one way are as busy as four both ways.
        let level = |tags: &[(&str, &str)]| traffic_level(RoadClass::Tertiary, false, None, traffic_lanes(&way(tags)));
        assert_eq!(level(&[("lanes", "2")]), MODERATE, "two lanes, one each way");
        assert_eq!(level(&[("lanes", "2"), ("oneway", "yes")]), BUSY, "two lanes, both one way");
        assert_eq!(level(&[("lanes", "2"), ("oneway", "-1")]), BUSY);
        assert_eq!(
            level(&[("lanes", "1"), ("oneway", "yes")]),
            MODERATE,
            "one lane one way is still a narrow street"
        );
        assert_eq!(level(&[("oneway", "yes")]), MODERATE, "no lanes tagged, nothing added");
        assert_eq!(traffic_lanes(&way(&[("lanes", "3"), ("oneway", "yes")])), Some(6));
    }

    /// `lanes` reads leading digits, doubled for a tagged oneway.
    #[test]
    fn lanes_both_ways_doubles_tagged_oneways() {
        for (value, expected) in [
            ("4", Some(4)),
            (" 3", Some(3)),
            ("2;3", Some(2)),
            ("3.5", Some(3)),
            ("4 lanes", Some(4)),
            ("abc", None),
            ("", None),
            ("none", None),
            ("-2", None),
            ("0", None),
        ] {
            assert_eq!(traffic_lanes(&way(&[("lanes", value)])), expected, "lanes={value:?}");
        }
        for (oneway, doubled) in [
            ("yes", true),
            ("true", true),
            ("1", true),
            ("-1", true),
            ("no", false),
            ("reversible", false),
            ("alternating", false),
        ] {
            let n = traffic_lanes(&way(&[("lanes", "2;3"), ("oneway", oneway)]));
            assert_eq!(n, Some(if doubled { 4 } else { 2 }), "oneway={oneway}");
        }
        // Not an untagged roundabout, and not lanes:forward / lanes:backward.
        assert_eq!(traffic_lanes(&way(&[("lanes", "2"), ("junction", "roundabout")])), Some(2));
        assert_eq!(traffic_lanes(&way(&[("lanes", "2"), ("lanes:forward", "2")])), Some(2));
        assert_eq!(traffic_lanes(&way(&[("oneway", "yes")])), None);
    }

    #[test]
    fn bike_infrastructure() {
        let k = |t: &[(&str, &str)]| bike_infra(&way(t));
        assert_eq!(k(&[("highway", "cycleway")]), INFRA_PATH);
        assert_eq!(k(&[("highway", "footway"), ("bicycle", "designated")]), INFRA_PATH);
        assert_eq!(k(&[("highway", "footway"), ("bicycle", "yes")]), INFRA_NONE, "a sidewalk you may ride on");
        assert_eq!(k(&[("highway", "secondary"), ("cycleway:right", "track")]), INFRA_PROTECTED);
        assert_eq!(k(&[("highway", "tertiary"), ("cycleway", "lane")]), INFRA_PAINT);
        assert_eq!(k(&[("highway", "residential"), ("cycleway", "shared_lane")]), INFRA_SHARROW);
        assert_eq!(k(&[("highway", "residential")]), INFRA_NONE);
        assert_eq!(
            k(&[("highway", "secondary"), ("cycleway:both", "lane"), ("cycleway:both:separation", "flex_post")]),
            INFRA_PROTECTED
        );
        assert_eq!(
            k(&[("highway", "primary"), ("cycleway:right", "lane"), ("cycleway:right:separation", "solid_line")]),
            INFRA_PAINT
        );
        // Representative urban street tagging combinations.
        for (tags, kind) in [
            (
                &[("highway", "primary"), ("oneway", "yes"), ("cycleway:left", "no"), ("cycleway:right", "lane")][..],
                INFRA_PAINT,
            ),
            (
                &[("highway", "primary"), ("cycleway:left", "lane"), ("cycleway:right", "shared_lane")],
                INFRA_PAINT,
            ),
            (&[("highway", "primary"), ("cycleway", "shared_lane")], INFRA_SHARROW),
            (&[("highway", "secondary"), ("cycleway", "track")], INFRA_PROTECTED),
            // Protected one way, paint the other: as a whole, the better of the two.
            (
                &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:right", "lane")],
                INFRA_PROTECTED,
            ),
            (&[("highway", "primary"), ("cycleway:left", "separate"), ("cycleway:right", "no")], INFRA_NONE),
            (
                &[("highway", "primary"), ("cycleway:left", "separate"), ("cycleway:right", "lane")],
                INFRA_PAINT,
            ),
            (&[("highway", "primary"), ("cycleway:both", "no")], INFRA_NONE),
            (&[("highway", "primary"), ("cycleway", "shoulder")], INFRA_NONE),
            (
                &[
                    ("highway", "residential"),
                    ("bicycle_road", "yes"),
                    ("cycleway:both", "shared_lane"),
                    ("cycleway:both:lane", "pictogram"),
                ],
                INFRA_SHARROW,
            ),
            (&[("highway", "residential"), ("bicycle_road", "yes")], INFRA_SHARROW),
            (&[("highway", "cycleway"), ("cycleway", "crossing")], INFRA_PATH),
            (&[("highway", "footway"), ("cycleway", "crossing")], INFRA_NONE),
            (&[("highway", "cycleway"), ("bicycle", "dismount")], INFRA_NONE),
            (&[("highway", "cycleway"), ("access", "private")], INFRA_NONE),
            (&[("highway", "cycleway"), ("access", "private"), ("bicycle", "permissive")], INFRA_PATH),
            (&[("highway", "path"), ("bicycle", "designated"), ("access", "no")], INFRA_PATH),
        ] {
            assert_eq!(k(tags), kind, "{tags:?}");
        }
        // Protection however it's tagged; paint, a buffer or the other side's posts aren't.
        let lane = [("highway", "secondary"), ("oneway", "yes"), ("cycleway:left", "no"), ("cycleway:right", "lane")];
        for (key, value, kind) in [
            ("cycleway:right:separation", "flex_post", INFRA_PROTECTED),
            ("cycleway:right:separation:left", "kerb", INFRA_PROTECTED),
            ("cycleway:both:separation", "parking_lane", INFRA_PROTECTED),
            ("cycleway:separation", "solid_line;bollard", INFRA_PROTECTED),
            ("cycleway:right:lane:separation", "planter", INFRA_PROTECTED),
            ("cycleway:right:separation", "solid_line", INFRA_PAINT),
            ("cycleway:right:separation:left", "buffer", INFRA_PAINT),
            ("cycleway:left:separation", "flex_post", INFRA_PAINT),
        ] {
            let mut tags = lane.to_vec();
            tags.push((key, value));
            assert_eq!(k(&tags), kind, "{key}={value}");
        }
        // The way as a whole is the better of its two directions.
        assert_eq!(
            k(&[("highway", "secondary"), ("cycleway:both", "lane"), ("cycleway:right:separation", "flex_post")]),
            INFRA_PROTECTED,
            "posts on one side: protected riding that way"
        );
    }

    /// Directional cycleway access and infrastructure rules (docs/TAGS.md).
    #[test]
    fn tags_read_directional_cycleway_rules() {
        let dirs = |t: &[(&str, &str)]| bike_directions(&way(t));
        let one = [("highway", "secondary"), ("oneway", "yes")];
        let with = |extra: &[(&'static str, &'static str)]| [&one[..], extra].concat();
        // Lanes with the flow on both sides of a one-way don't open it the other way.
        assert_eq!(dirs(&with(&[("cycleway:both", "lane")])), (true, false));
        assert_eq!(dirs(&with(&[("cycleway:both", "separate")])), (true, false));
        // A contraflow lane opens it, however it's said, without closing the flow.
        for extra in [
            &[("cycleway:left", "lane"), ("cycleway:left:oneway", "-1")][..],
            &[("cycleway:both", "lane"), ("cycleway:both:oneway", "no")],
            &[("cycleway", "lane"), ("cycleway:oneway", "no")],
            &[("cycleway", "opposite_share_busway")],
            &[("cycleway:both", "opposite_lane")],
        ] {
            assert_eq!(dirs(&with(extra)), (true, true), "{extra:?}");
        }
        // On a street flowing against its drawing, a lane with the flow opens nothing.
        let back = [("highway", "secondary"), ("oneway", "-1")];
        assert_eq!(
            dirs(&[&back[..], &[("cycleway:right", "lane"), ("cycleway:right:oneway", "-1")]].concat()),
            (false, true)
        );
        assert_eq!(
            dirs(&[&back[..], &[("cycleway:left", "lane"), ("cycleway:left:oneway", "yes")]].concat()),
            (true, true)
        );
        // A two-way tag on a side with nothing on it opens nothing.
        assert_eq!(dirs(&with(&[("cycleway:both:oneway", "no")])), (true, false));

        let d = |t: &[(&str, &str)]| bike_infra_directions(&way(t));
        // A roundabout runs one way, its lanes too.
        assert_eq!(
            d(&[("highway", "secondary"), ("junction", "roundabout"), ("cycleway:right", "track")]),
            (INFRA_PROTECTED, INFRA_NONE)
        );
        // A cycleway drawn as its own way opposite is a track there: one each side.
        assert_eq!(
            d(&[("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "separate")]),
            (INFRA_PROTECTED, INFRA_NONE)
        );
        // A side's own marking and separation win over the general ones.
        let lane = [("highway", "secondary"), ("oneway", "yes"), ("cycleway:right", "lane")];
        let k = |extra: &[(&'static str, &'static str)]| bike_infra(&way(&[&lane[..], extra].concat()));
        assert_eq!(k(&[("cycleway:lane", "pictogram"), ("cycleway:right:lane", "exclusive")]), INFRA_PAINT);
        assert_eq!(k(&[("cycleway:lane", "pictogram")]), INFRA_SHARROW);
        assert_eq!(k(&[("cycleway:separation", "bollard"), ("cycleway:right:separation", "no")]), INFRA_PAINT);
        assert_eq!(k(&[("cycleway:separation", "bollard"), ("cycleway:left:separation", "no")]), INFRA_PROTECTED);
        assert_eq!(k(&[("cycleway:right:separation", "solid_line; flex_post")]), INFRA_PROTECTED);
    }

    #[test]
    fn lone_tracks_on_one_way_streets_follow_the_country_habit() {
        // Expected drawing-order directions, independent of the near-side calculation.
        for (oneway, left_hand, left, right) in [
            ("yes", false, (false, true), (true, false)),
            ("yes", true, (true, false), (false, true)),
            ("-1", false, (false, true), (true, false)),
            ("-1", true, (true, false), (false, true)),
        ] {
            for (side, by_side) in [(Side::Left, left), (Side::Right, right)] {
                let key = format!("cycleway:{}", side.as_str());
                let tags = [("highway", "secondary"), ("oneway", oneway), ("oneway:bicycle", "no"), (&key, "track")];
                for habit in [TrackHabit::BySide, TrackHabit::TwoWay] {
                    let rules = Rules {
                        left_hand,
                        one_way_tracks: habit,
                        ..Rules::default()
                    };
                    let raw = way(&tags);
                    let w = Implied::new(&raw, rules);
                    let want = if habit == TrackHabit::TwoWay { (true, true) } else { by_side };
                    assert_eq!(serves(&w, side), want, "{oneway}, {left_hand}, {side:?}, {habit:?}");
                    assert_eq!(track_directions(&w), want);
                    assert_eq!(track_held(&w), habit == TrackHabit::BySide);
                    assert_eq!(
                        bike_infra_directions(&w),
                        (
                            if want.0 { INFRA_PROTECTED } else { INFRA_NONE },
                            if want.1 { INFRA_PROTECTED } else { INFRA_NONE }
                        )
                    );
                    assert_eq!(WithoutTracks(&w).one_way_tracks(), habit);
                    assert_eq!(OpenBike(&w).one_way_tracks(), habit);
                    let direction_key = format!("cycleway:{}:oneway", side.as_str());
                    for (own, explicit) in [("yes", (true, false)), ("-1", (false, true)), ("no", (true, true))] {
                        let explicit_tags = [&tags[..], &[(&direction_key, own)]].concat();
                        let raw = way(&explicit_tags);
                        assert_eq!(serves(&Implied::new(&raw, rules), side), explicit);
                    }
                }
            }
        }
    }

    #[test]
    fn lone_track_habits_leave_other_direction_rules_alone() {
        let base = [
            ("highway", "secondary"),
            ("oneway", "yes"),
            ("oneway:bicycle", "no"),
            ("cycleway:left", "track"),
        ];
        for habit in [TrackHabit::BySide, TrackHabit::TwoWay] {
            let rules = Rules {
                one_way_tracks: habit,
                ..Rules::default()
            };
            let serves_left = |tags: &[(&str, &str)]| serves(&Implied::new(&way(tags), rules), Side::Left);
            for key in ["cycleway:left:oneway", "cycleway:both:oneway", "cycleway:oneway"] {
                for (value, want) in [
                    ("yes", (true, false)),
                    ("1", (true, false)),
                    ("true", (true, false)),
                    ("-1", (false, true)),
                    ("no", (true, true)),
                ] {
                    assert_eq!(serves_left(&[&base[..], &[(key, value)]].concat()), want, "{key}={value}, {habit:?}");
                }
            }
            for other in [
                "track",
                "opposite_track",
                "lane",
                "opposite_lane",
                "buffered_lane",
                "separate",
                "opposite",
                "share_busway",
                "opposite_share_busway",
            ] {
                assert_eq!(
                    serves_left(&[&base[..], &[("cycleway:right", other)]].concat()),
                    (true, false),
                    "{other}, {habit:?}"
                );
            }
            // Without a lift the track still carries the traffic flow.
            let no_lift = [("highway", "secondary"), ("oneway", "yes"), ("cycleway:left", "track")];
            assert_eq!(serves_left(&no_lift), (true, false));
            let want = if habit == TrackHabit::TwoWay { (true, true) } else { (false, true) };
            for lift in ["yes", "designated"] {
                assert_eq!(serves_left(&[&no_lift[..], &[("bicycle:backward", lift)]].concat()), want);
            }
            for other in ["no", "shared_lane", "shoulder", "unknown"] {
                assert_eq!(serves_left(&[&base[..], &[("cycleway:right", other)]].concat()), want);
            }
            // An unrecognised facility direction falls through to the habit.
            assert_eq!(serves_left(&[&base[..], &[("cycleway:left:oneway", "unknown")]].concat()), want);
            for key in ["cycleway", "cycleway:both"] {
                let tags = [("highway", "secondary"), ("oneway", "yes"), ("oneway:bicycle", "no"), (key, "track")];
                let raw = way(&tags);
                let w = Implied::new(&raw, rules);
                assert_eq!(bike_infra_directions(&w), (INFRA_PROTECTED, INFRA_NONE));
            }
            for value in ["lane", "opposite_track", "opposite_lane"] {
                let tags = [("highway", "secondary"), ("oneway", "yes"), ("oneway:bicycle", "no"), ("cycleway:left", value)];
                assert_eq!(serves_left(&tags), if value.starts_with("opposite") { (false, true) } else { (true, false) });
            }
            // Rule 2 still makes a lone track on a two-way street two-way.
            assert_eq!(serves_left(&[("highway", "secondary"), ("cycleway:left", "track")]), (true, true));
            let roundabout = [
                ("highway", "secondary"),
                ("junction", "roundabout"),
                ("oneway:bicycle", "no"),
                ("cycleway:left", "track"),
            ];
            assert_eq!(serves_left(&roundabout), want);
            assert_eq!(serves_left(&[&roundabout[..], &[("oneway", "no")]].concat()), (true, true));
        }
    }

    #[test]
    fn lone_track_country_rules_reach_stored_infra_and_priority() {
        let tags = [
            ("highway", "secondary"),
            ("oneway", "yes"),
            ("oneway:bicycle", "no"),
            ("cycleway:left", "track"),
        ];
        for id in ["AR", "FR", "US"] {
            let rules = crate::countries::rules_for(id);
            // Also exercise the conditional-access wrapper around Implied.
            for extra in [&[][..], &[("bicycle:conditional", "yes @ (2026-10-15)")][..]] {
                let w = under(rules, &[&tags[..], extra].concat()).unwrap();
                let two_way = id == "AR";
                assert_eq!(
                    (w.infra_for(false), w.infra_for(true)),
                    (if two_way { INFRA_PROTECTED } else { INFRA_NONE }, INFRA_PROTECTED),
                    "{id}"
                );
                assert_eq!(w.infra & INFRA_TRACK_HELD != 0, !two_way, "{id}");
                assert_eq!(w.bike_priority, if two_way { sidewinder_core::kinds::TRACK_PRIORITY } else { 0.8 }, "{id}");
            }
        }
        assert!(crate::countries::rules_for("US").is_default());
    }

    /// GraphHopper credits a track to the whole way; a track that carries one
    /// direction is left out of the stored priority and flagged.
    #[test]
    fn a_one_way_track_is_held_out_of_the_way_priority() {
        let both = [("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "no")];
        assert!(!track_held(&way(&both)), "rule 2: two-way");
        assert_eq!(stored_bike_priority(&way(&both)), sidewinder_core::kinds::TRACK_PRIORITY);
        let paired = [("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "lane")];
        assert!(track_held(&way(&paired)));
        assert_eq!(stored_bike_priority(&way(&paired)), 0.9, "the secondary with its painted lane");
        assert_eq!(
            bike_priority(&way(&paired)),
            sidewinder_core::kinds::TRACK_PRIORITY,
            "GraphHopper's own reading"
        );
        let one_way = [("highway", "tertiary"), ("oneway", "yes"), ("cycleway:left", "track")];
        assert!(track_held(&way(&one_way)));
        assert!(!track_held(&way(&[("highway", "secondary"), ("cycleway:both", "track")])), "a track each way");
    }

    #[test]
    fn bike_infrastructure_by_direction() {
        let d = |t: &[(&str, &str)]| bike_infra_directions(&way(t));
        for (tags, along, against) in [
            // A one-sided track with a lane opposite carries its own side's
            // traffic: 14th St NW, San Jacinto Blvd, E Yesler Way and Chouteau
            // Ave as mapped (protected eastbound, paint westbound), then
            // Bayshore Blvd the other way round.
            (
                &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:right", "lane")][..],
                INFRA_PAINT,
                INFRA_PROTECTED,
            ),
            (
                &[("highway", "secondary"), ("cycleway:left", "lane"), ("cycleway:right", "track")],
                INFRA_PROTECTED,
                INFRA_PAINT,
            ),
            // With nothing (or sharrows) opposite, it is two-way; so is
            // Chouteau once OSM says so.
            (
                &[("highway", "secondary"), ("cycleway:right", "track"), ("cycleway:left", "no")],
                INFRA_PROTECTED,
                INFRA_PROTECTED,
            ),
            (
                &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:right", "shared_lane")],
                INFRA_PROTECTED,
                INFRA_PROTECTED,
            ),
            (
                &[
                    ("highway", "secondary"),
                    ("cycleway:left", "track"),
                    ("cycleway:right", "lane"),
                    ("cycleway:left:oneway", "no"),
                ],
                INFRA_PROTECTED,
                INFRA_PROTECTED,
            ),
            // Tracks on both sides are two one-way tracks; a one-sided lane carries the traffic beside it.
            (&[("highway", "secondary"), ("cycleway:both", "track")], INFRA_PROTECTED, INFRA_PROTECTED),
            (&[("highway", "secondary"), ("cycleway:left", "lane")], INFRA_NONE, INFRA_PAINT),
            // An explicit :oneway wins.
            (
                &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:left:oneway", "-1")],
                INFRA_NONE,
                INFRA_PROTECTED,
            ),
            (
                &[("highway", "secondary"), ("cycleway:right", "lane"), ("cycleway:left", "no")],
                INFRA_PAINT,
                INFRA_NONE,
            ),
            (
                &[("highway", "secondary"), ("oneway", "yes"), ("cycleway:left", "track")],
                INFRA_PROTECTED,
                INFRA_NONE,
            ),
            (
                &[("highway", "residential"), ("oneway", "yes"), ("cycleway", "opposite_lane")],
                INFRA_NONE,
                INFRA_PAINT,
            ),
            (
                &[("highway", "secondary"), ("cycleway:left", "track"), ("cycleway:left:oneway", "no")],
                INFRA_PROTECTED,
                INFRA_PROTECTED,
            ),
            (
                &[
                    ("highway", "secondary"),
                    ("oneway", "yes"),
                    ("cycleway:left", "track"),
                    ("cycleway:right", "lane"),
                ],
                INFRA_PROTECTED,
                INFRA_NONE,
            ),
            (
                &[("highway", "secondary"), ("oneway", "-1"), ("cycleway:right", "lane")],
                INFRA_NONE,
                INFRA_PAINT,
            ),
            (
                &[
                    ("highway", "secondary"),
                    ("oneway", "yes"),
                    ("cycleway:right", "lane"),
                    ("cycleway:right:oneway", "-1"),
                ],
                INFRA_NONE,
                INFRA_PAINT,
            ),
            (&[("highway", "secondary"), ("cycleway", "lane")], INFRA_PAINT, INFRA_PAINT),
            (&[("highway", "cycleway")], INFRA_PATH, INFRA_PATH),
            (&[("highway", "residential"), ("bicycle_road", "yes")], INFRA_SHARROW, INFRA_SHARROW),
        ] {
            assert_eq!(d(tags), (along, against), "{tags:?}");
        }
        // Old graphs (no marker) read one kind both ways.
        let old = WayInfo {
            infra: INFRA_PAINT,
            ..Default::default()
        };
        assert_eq!((old.infra_for(false), old.infra_for(true)), (INFRA_PAINT, INFRA_PAINT));
        let new = WayInfo {
            infra: INFRA_BY_DIRECTION | INFRA_PAINT | (INFRA_PROTECTED << 3),
            ..Default::default()
        };
        assert_eq!(
            (new.infra_for(false), new.infra_for(true), new.infra_best()),
            (INFRA_PAINT, INFRA_PROTECTED, INFRA_PROTECTED)
        );
    }

    fn under(rules: Rules, tags: &[(&str, &str)]) -> Option<WayInfo> {
        let date = crate::conditional::Date::parse("2026-10-15").unwrap();
        way_info_in(&way(tags), 1, date, rules, &mut |_| 0).map(|x| x.0)
    }

    const LONDON: Rules = Rules {
        left_hand: true,
        defaults: Defaults::EnglandWales,
        one_way_tracks: TrackHabit::BySide,
    };
    const TOKYO: Rules = Rules {
        left_hand: true,
        defaults: Defaults::Japan,
        one_way_tracks: TrackHabit::BySide,
    };
    const PARIS: Rules = Rules {
        left_hand: false,
        defaults: Defaults::TrunkClosed,
        one_way_tracks: TrackHabit::BySide,
    };

    const BRISBANE: Rules = Rules {
        left_hand: true,
        defaults: Defaults::FootpathRiding,
        one_way_tracks: TrackHabit::BySide,
    };

    #[test]
    fn footpaths_are_ridden_where_anyone_may_ride_them() {
        let speeds = |rules, tags: &[(&str, &str)]| under(rules, tags).map(|w| (w.bike_speed_fwd, w.bike_speed_bwd));
        let footway = [("highway", "footway")];
        let sidewalk = [("highway", "footway"), ("footway", "sidewalk")];
        assert_eq!(speeds(BRISBANE, &sidewalk), speeds(Rules::default(), &sidewalk), "a sidewalk stays pushed");
        assert_eq!(speeds(Rules::default(), &footway), Some((6.0, 6.0)), "pushed under GraphHopper's rules");
        assert_eq!(speeds(BRISBANE, &footway), Some((12.0, 12.0)), "ridden in Brisbane");
        let (gh, au) = (under(Rules::default(), &footway).unwrap(), under(BRISBANE, &footway).unwrap());
        assert_eq!(gh.bike_priority, au.bike_priority, "no more wanted than before");
        assert_eq!(gh.has3(W3_FOOTWAY), au.has3(W3_FOOTWAY), "Calm's footway factor stands");
        // A footway that says something for itself keeps it.
        assert_eq!(
            speeds(BRISBANE, &[("highway", "footway"), ("bicycle", "dismount")]),
            speeds(Rules::default(), &[("highway", "footway"), ("bicycle", "dismount")])
        );
        assert_eq!(
            under(BRISBANE, &[("highway", "footway"), ("bicycle", "no")]).map(|w| w.has3(W3_FOOTWAY)),
            Some(true)
        );
        assert_eq!(speeds(BRISBANE, &[("highway", "footway"), ("bicycle", "designated")]), Some((18.0, 18.0)));
        assert_eq!(
            speeds(BRISBANE, &[("highway", "pedestrian")]),
            speeds(Rules::default(), &[("highway", "pedestrian")]),
            "a mall isn't a footpath"
        );
        assert_eq!(speeds(BRISBANE, &[("highway", "steps")]), speeds(Rules::default(), &[("highway", "steps")]));
    }

    #[test]
    fn the_default_rules_are_way_info_on_exactly() {
        let date = crate::conditional::Date::parse("2026-10-15").unwrap();
        for tags in [
            &[("highway", "secondary"), ("cycleway:left", "lane")][..],
            &[("highway", "footway"), ("designation", "public_footpath")],
            &[("highway", "cycleway")],
            &[("highway", "trunk")],
        ] {
            let a = way_info_on(&way(tags), 1, date, &mut |_| 0).map(|x| bytemuck::bytes_of(&x.0).to_vec());
            let b = way_info_in(&way(tags), 1, date, Rules::default(), &mut |_| 0).map(|x| bytemuck::bytes_of(&x.0).to_vec());
            assert_eq!(a, b, "{tags:?}");
        }
    }

    #[test]
    fn lanes_serve_the_left_where_traffic_drives_on_the_left() {
        let dirs = |w: WayInfo| (w.infra_for(false), w.infra_for(true));
        // Mapped as in London and Tokyo: a lane on one side of a two-way street.
        let left = [("highway", "secondary"), ("cycleway:left", "lane")];
        let right = [("highway", "secondary"), ("cycleway:right", "lane"), ("cycleway:both", "no")];
        assert_eq!(dirs(under(Rules::default(), &left).unwrap()), (INFRA_NONE, INFRA_PAINT));
        assert_eq!(dirs(under(LONDON, &left).unwrap()), (INFRA_PAINT, INFRA_NONE));
        assert_eq!(dirs(under(TOKYO, &right).unwrap()), (INFRA_NONE, INFRA_PAINT));
        // A one-sided track with nothing opposite is two-way on either side of the road.
        let track = [("highway", "primary"), ("cycleway:left", "track")];
        assert_eq!(dirs(under(LONDON, &track).unwrap()), (INFRA_PROTECTED, INFRA_PROTECTED));
        // A one-way street's lanes carry its flow, whichever side they're on.
        let oneway = [("highway", "tertiary"), ("oneway", "yes"), ("cycleway:right", "lane")];
        assert_eq!(dirs(under(LONDON, &oneway).unwrap()), (INFRA_PAINT, INFRA_NONE));
        assert!(under(LONDON, &left).unwrap().has3(W3_LEFT_HAND));
        assert!(!under(PARIS, &left).unwrap().has3(W3_LEFT_HAND));
    }

    #[test]
    fn england_and_wales_rights_of_way() {
        // Sunnyside Passage, Wimbledon: a public footpath. No bikes, pushing included.
        let footpath = [("highway", "footway"), ("designation", "public_footpath"), ("surface", "asphalt")];
        assert!(under(Rules::default(), &footpath).unwrap().has(W_BIKE));
        let w = under(LONDON, &footpath).unwrap();
        assert!(!w.has(W_BIKE) && w.has(W_FOOT));
        // A bridleway drawn as a footway may be ridden, not just pushed.
        let bridleway = [("highway", "footway"), ("designation", "public_bridleway")];
        let pushed = under(Rules::default(), &bridleway).unwrap();
        let ridden = under(LONDON, &bridleway).unwrap();
        assert!(
            ridden.has(W_BIKE) && ridden.bike_speed_fwd > pushed.bike_speed_fwd,
            "{} {}",
            ridden.bike_speed_fwd,
            pushed.bike_speed_fwd
        );
        // A way's own tags win.
        let allowed = [("highway", "footway"), ("designation", "public_footpath"), ("bicycle", "yes")];
        assert!(under(LONDON, &allowed).unwrap().has(W_BIKE));
        let closed = [("highway", "bridleway"), ("designation", "public_bridleway"), ("bicycle", "no")];
        assert!(!under(LONDON, &closed).unwrap().has(W_BIKE));
        // Scotland has a right of access: no designation rules there.
        let scotland = Rules {
            left_hand: true,
            defaults: Defaults::Standard,
            one_way_tracks: TrackHabit::BySide,
        };
        assert!(under(scotland, &footpath).unwrap().has(W_BIKE));
    }

    #[test]
    fn japans_cycleways_are_for_bikes() {
        // Komazawa Olympic Park's cycle course.
        let course = [("highway", "cycleway"), ("bicycle", "designated")];
        assert!(under(Rules::default(), &course).unwrap().has(W_FOOT));
        let w = under(TOKYO, &course).unwrap();
        assert!(w.has(W_BIKE) && !w.has(W_FOOT));
        let shared = [("highway", "cycleway"), ("foot", "designated")];
        assert!(under(TOKYO, &shared).unwrap().has(W_FOOT));
        // A footway with bikes allowed is the shared kind.
        let sidewalk = [("highway", "footway"), ("bicycle", "yes")];
        let w = under(TOKYO, &sidewalk).unwrap();
        assert!(w.has(W_FOOT) && w.has(W_BIKE));
    }

    #[test]
    fn trunks_are_expressways_where_the_country_says_so() {
        let trunk = [("highway", "trunk")];
        let w = under(Rules::default(), &trunk).unwrap();
        assert!(w.has(W_BIKE) && w.has(W_FOOT));
        let closed = under(PARIS, &trunk).unwrap();
        assert!(!closed.has(W_BIKE | W_FOOT) && closed.has3(W3_CLOSED), "retained as a closed junction arm");
        let lane = [("highway", "trunk"), ("cycleway:right", "lane")];
        let w = under(PARIS, &lane).unwrap();
        assert!(w.has(W_BIKE) && !w.has(W_FOOT));
        let sidewalk = [("highway", "trunk_link"), ("sidewalk", "both")];
        let w = under(PARIS, &sidewalk).unwrap();
        assert!(!w.has(W_BIKE) && w.has(W_FOOT));
        let tagged = [("highway", "trunk"), ("bicycle", "yes")];
        assert!(under(PARIS, &tagged).unwrap().has(W_BIKE));
    }

    #[test]
    fn mtb_scale_clamps_without_overflow() {
        for (raw, expected) in [("0", 1u8), ("1", 2), ("6", 7), ("14", 15), ("20", 15), ("255", 15), ("255+", 15)] {
            let tags = [("highway", "path"), ("mtb:scale", raw)];
            let w = under(Rules::default(), &tags).unwrap();
            assert_eq!(w.mtb, expected, "mtb:scale={raw}");
            let (hot, cold) = sidewinder_core::graph::split_way(&w, &[0, 0], b"");
            assert_eq!(hot.to_way_info(cold).mtb, w.mtb, "lossless HotWay round-trip for mtb:scale={raw}");
        }
    }
}
