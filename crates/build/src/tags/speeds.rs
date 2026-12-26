// Speed tag parsing and bike average speed:
// Ported from GraphHopper 11.1 (https://github.com/graphhopper/graphhopper/tree/11.1),
// Copyright 2012 - 2024 GraphHopper GmbH, under the Apache License, Version 2.0.
// Modified for Sidewinder: Rust graph/types, local models and subsequent fixes.
// See NOTICE and LICENSES/Apache-2.0.txt; this is not an unchanged upstream file.

//! Speed parsing, statutory national speed defaults, and GraphHopper's bike average speed.

use super::rules::Implied;
use super::{INTENDED, ONEWAYS, Rules, Tags, has, is, is_bike_designated, is_roundabout, lanes};
use std::borrow::{Borrow, Cow};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct OwnedSpeedKey(String, String);

trait SpeedKey {
    fn pair(&self) -> (&str, &str);
}

impl SpeedKey for OwnedSpeedKey {
    fn pair(&self) -> (&str, &str) {
        (&self.0, &self.1)
    }
}

impl SpeedKey for (&str, &str) {
    fn pair(&self) -> (&str, &str) {
        *self
    }
}

impl<'a> Borrow<dyn SpeedKey + 'a> for OwnedSpeedKey {
    fn borrow(&self) -> &(dyn SpeedKey + 'a) {
        self
    }
}

impl PartialEq for dyn SpeedKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.pair() == other.pair()
    }
}

impl Eq for dyn SpeedKey + '_ {}

impl Hash for dyn SpeedKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.pair().hash(state);
    }
}

/// Optional external table of national default speeds loaded from a TSV file
/// (`CODE\tKIND\tSPEED` per line, `#` comments ignored).
#[derive(Clone, Debug, Default)]
pub struct DefaultSpeeds {
    entries: HashMap<OwnedSpeedKey, String>,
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
        let mut entries = HashMap::new();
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
            entries.insert(OwnedSpeedKey(code.to_ascii_uppercase(), kind.to_ascii_lowercase()), speed.to_string());
        }
        Ok(Self { entries })
    }

    /// Loads a tab-separated default-speeds file from disk.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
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
            .find_map(|&c| names.iter().find_map(|&n| self.entries.get(&(c, n) as &dyn SpeedKey)))
            .map(String::as_str)
    }

    fn uses_mph(&self, code: &str, country: &str) -> Option<bool> {
        self.lookup(code, country, &["urban", "other"])
            .map(|s| s.trim_end().to_ascii_lowercase().ends_with("mph"))
    }
}

static HAS_DEFAULT_SPEEDS_OVERRIDE: AtomicBool = AtomicBool::new(false);
static DEFAULT_SPEEDS_OVERRIDE: RwLock<Option<DefaultSpeeds>> = RwLock::new(None);

/// Loads an external default-speeds TSV file to override built-in statutory defaults
/// for subsequent builds in this process.
pub fn load_default_speeds(path: &Path) -> anyhow::Result<usize> {
    let table = DefaultSpeeds::load(path)?;
    let count = table.len();
    *DEFAULT_SPEEDS_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = Some(table);
    HAS_DEFAULT_SPEEDS_OVERRIDE.store(true, Ordering::Release);
    Ok(count)
}

/// A speed named by a country's code: `DE:urban`, `BE-VLG:rural`, `CA:ON:urban`
/// (a province), `GB:nsl_single`, `DE:zone30`, `DE:zone:30`, `DE:30`. None for
/// a code not present in the statutory defaults (or custom override). `ES:urban`
/// uses the way's layout.
pub fn default_speed(v: &str, w: &(impl Tags + ?Sized), backward: bool) -> Option<f32> {
    if HAS_DEFAULT_SPEEDS_OVERRIDE.load(Ordering::Acquire) {
        let guard = DEFAULT_SPEEDS_OVERRIDE.read().unwrap_or_else(|e| e.into_inner());
        default_speed_with(v, w, backward, guard.as_ref())
    } else {
        default_speed_with(v, w, backward, None)
    }
}

fn upper_code_into<'a>(buf: &'a mut [u8; 32], c: &str, sub: Option<&str>) -> Cow<'a, str> {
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
        Cow::Borrowed(std::str::from_utf8(&buf[..total]).expect("uppercased ASCII code is valid UTF-8"))
    } else if let Some(s) = sub {
        Cow::Owned(format!("{}-{}", c.to_ascii_uppercase(), s.to_ascii_uppercase()))
    } else {
        Cow::Owned(c.to_ascii_uppercase())
    }
}

fn lower_into<'a>(buf: &'a mut [u8; 64], prefix: &str, s: &str) -> Cow<'a, str> {
    let total = prefix.len() + s.len();
    if s.is_ascii() && prefix.is_ascii() && total <= buf.len() {
        buf[..prefix.len()].copy_from_slice(prefix.as_bytes());
        for (dst, &src) in buf[prefix.len()..total].iter_mut().zip(s.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        Cow::Borrowed(std::str::from_utf8(&buf[..total]).expect("lowercased ASCII kind is valid UTF-8"))
    } else if prefix.is_empty() {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Owned(format!("{prefix}{}", s.to_ascii_lowercase()))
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
        } else if hw == "living_street" && is_bike_designated(w) {
            // An explicitly bike-designated living street (e.g. a transit/bike mall)
            // rides up to ordinary bike speed, still capped by posted maxspeed and surface.
            speed = speed.max(18.0);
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

/// A permission to ride leaves surface, smoothness and posted speeds alone.
pub(super) struct OpenBike<'a, W: Tags + ?Sized>(pub(super) &'a W);
impl<W: Tags + ?Sized> Tags for OpenBike<'_, W> {
    fn tag(&self, k: &str) -> Option<&str> {
        if k == "bicycle" && !is_bike_designated(self.0) {
            Some("yes")
        } else {
            self.0.tag(k)
        }
    }
    forward_tags!(0, each);
}

pub fn riding_speed(w: &(impl Tags + ?Sized), network: bool) -> (f32, f32) {
    bike_speed(&OpenBike(w), network)
}

/// `riding_speed` under the country's rules.
pub fn riding_speed_in(w: &(impl Tags + ?Sized), rules: Rules, network: bool) -> (f32, f32) {
    riding_speed(&Implied::new(w, rules), network)
}
