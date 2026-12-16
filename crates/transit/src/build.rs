//! Building a region's timetable from its feeds, a feed at a time: each feed's
//! trips become UTC trips with day sets, grouped by stop pattern; then stops
//! are numbered along a Hilbert curve, patterns split into routes no trip
//! overtakes in, running times shared within a route, and day sets shared
//! everywhere.

use crate::bikes;
use crate::gtfs::{self, Feed};
use crate::intern::Interner;
use crate::ledger::Entry;
use crate::tt::{self, DAYS, Days, LineRec, NONE, RouteRec, StationRec, StopRec, Tables, TripRec, TripRule};
use anyhow::{Context, Result, ensure};
use chrono::{NaiveDate, TimeZone};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Maximum cumulative expanded stop-times allowed for a single feed's `frequencies.txt`.
const MAX_FREQ_EXPANDED_STOP_TIMES: usize = 50_000_000;

/// A feed to build from: its ledger entry and its zip.
pub struct Source<'a> {
    pub entry: &'a Entry,
    pub path: PathBuf,
}

/// A stop as read, before numbering.
struct RawStop {
    lon: f64,
    lat: f64,
    name: u32,
    gtfs: u32,
    feed: u16,
    tz: u16,
    wheelchair: u8,
    /// Its parent station, as "feed/stop_id"; empty if none.
    parent: String,
    norm: String,
}

struct Variant {
    pattern: u32,
    provenance: tt::Provenance,
    first_dep: u32,
    profile: Vec<u32>,
    days: Days,
    bikes: u8,
    wheelchair: u8,
    headsign: u32,
    gtfs: u32,
}

/// A pattern: its line and its stops with boarding rules, and a shape.
struct Pattern {
    line: u32,
    stops: Vec<(u32, u8)>,
    /// (feed, shape id) of its first trip with one.
    shape: Option<(u16, String)>,
}

pub struct Report {
    pub feeds: Vec<Value>,
    pub stats: Value,
}

/// Unix seconds of GTFS's service-day origin: noon minus 12 hours, local time,
/// so the right hour on a day the clocks change.
pub fn day_origin(tz: chrono_tz::Tz, d: NaiveDate) -> i64 {
    let noon = d.and_hms_opt(12, 0, 0).expect("valid noon time");
    tz.from_local_datetime(&noon).earliest().map_or(0, |t| t.timestamp()) - 43_200
}

fn hilbert(x: u32, y: u32) -> u64 {
    let (mut x, mut y) = (u64::from(x), u64::from(y));
    let n: u64 = 1 << 16;
    let mut d = 0u64;
    let mut s = n / 2;
    while s > 0 {
        let rx = u64::from(x & s > 0);
        let ry = u64::from(y & s > 0);
        d += s * s * ((3 * rx) ^ ry);
        if ry == 0 {
            if rx == 1 {
                x = n - 1 - x;
                y = n - 1 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
        s /= 2;
    }
    d
}

/// A stop's name for matching stations across feeds: lower case, letters
/// and digits only, without generic transit stop words.
fn normalise(name: &str) -> String {
    const NOISE: [&str; 13] = [
        "station", "stn", "rail", "train", "metro", "tram", "bus", "stop", "platform", "track", "bay", "the", "and",
    ];
    name.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !NOISE.contains(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// "#RRGGBB" as 0x01RRGGBB, or 0.
fn colour(s: &str) -> u32 {
    let s = s.trim().trim_start_matches('#');
    if s.len() == 6 {
        u32::from_str_radix(s, 16).map_or(0, |v| v | 0x0100_0000)
    } else {
        0
    }
}

/// Display name for a transit line: "Bus 13", "Blue Line", "Ferry F4".
fn line_name(mode: u8, short: &str, long: &str) -> String {
    match bikes::shown(mode) {
        "bus" => format!("Bus {}", if short.is_empty() { long } else { short }).trim().to_string(),
        "ferry" => {
            let name = if long.is_empty() { short } else { long };
            if name.to_lowercase().contains("ferry") {
                name.to_string()
            } else {
                format!("Ferry {name}").trim().to_string()
            }
        }
        _ => if long.is_empty() { short } else { long }.to_string(),
    }
}

/// Fills in missing times (non-timepoints) linearly between the known ones,
/// by position. None if the first or last time is missing, or times go back.
fn times(rows: &[gtfs::StopTime]) -> Option<Vec<(i32, i32)>> {
    let mut t: Vec<(i32, i32)> = rows
        .iter()
        .map(|r| {
            let a = if r.arr < 0 { r.dep } else { r.arr };
            let d = if r.dep < 0 { r.arr } else { r.dep };
            (a, d)
        })
        .collect();
    if t.first()?.1 < 0 || t.last()?.0 < 0 {
        return None;
    }
    let mut i = 0;
    while i < t.len() {
        if t[i].0 >= 0 {
            i += 1;
            continue;
        }
        let a = i - 1;
        let mut b = i;
        while t[b].0 < 0 {
            b += 1;
        }
        let (from, to) = (t[a].1, t[b].0);
        for (k, x) in t.iter_mut().enumerate().take(b).skip(i) {
            let v = (i64::from(from) + (i64::from(to) - i64::from(from)) * (k - a) as i64 / (b - a) as i64) as i32;
            *x = (v, v);
        }
        i = b;
    }
    for w in t.windows(2) {
        if w[0].1 < w[0].0 || w[1].0 < w[0].1 {
            return None;
        }
    }
    Some(t)
}

/// A trip of a block: (first departure, trip, first stop, last stop, last arrival).
type BlockTrip = (i32, u32, u32, u32, i32);

/// Feeds' rules between stops: (from, to) -> (transfer type, least seconds).
pub type StopRules = HashMap<(u32, u32), (u8, u32)>;

pub struct Builder {
    first_day: NaiveDate,
    t0: i64,
    strings: Interner,
    stops: Vec<RawStop>,
    /// Per feed: GTFS stop index -> raw stop.
    stop_of: Vec<HashMap<u32, u32>>,
    lines: Vec<LineRec>,
    patterns: Vec<Pattern>,
    pattern_index: HashMap<(u32, Vec<(u32, u8)>), u32>,
    variants: Vec<Variant>,
    gtfs_trip_id: Vec<u32>,
    /// Stop-pair rules: (from raw stop, to raw stop) -> (kind, min seconds).
    stop_rules: StopRules,
    trip_rules: Vec<TripRule>,
    /// GTFS trip -> the GTFS trip its block continues as.
    block_next: HashMap<u32, u32>,
    /// Entrances by their station ("feed/stop_id"): [lng, lat].
    pub entrances: HashMap<String, Vec<[f64; 2]>>,
    shapes: HashMap<(u16, String), Vec<[f64; 2]>>,
    time_zones: Vec<String>,
    feeds: Vec<Value>,
    bike_rules: Vec<Value>,
    /// Feeds whose calendars ended before the build date: not built, and kept
    /// out of `validUntil`, so one stale feed can't end a whole region's.
    left_out: Vec<Value>,
}

struct FeedCtx<'a> {
    fi: u16,
    entry: &'a Entry,
    rules: &'a bikes::FeedRules,
    stop_of: &'a HashMap<u32, u32>,
    excluded: &'a [bool],
}

struct FeedTripStats {
    gtfs_base: u32,
    blocks: HashMap<(u32, u32), Vec<BlockTrip>>,
    variants: usize,
}

#[derive(Default)]
struct FreqTotals {
    departures: usize,
    stop_times: usize,
}

struct VariantSpec {
    pattern: u32,
    tz: chrono_tz::Tz,
    zone: u16,
    timing: u16,
    profile: Vec<u32>,
    bikes: u8,
    wheelchair: u8,
    headsign: u32,
    gtfs: u32,
}

fn expand_stop(stops: &[gtfs::Stop], stop_of: &HashMap<u32, u32>, s: u32) -> Vec<u32> {
    if let Some(&r) = stop_of.get(&s) {
        return vec![r];
    }
    let id = &stops[s as usize].id;
    stops
        .iter()
        .enumerate()
        .filter(|(_, c)| &c.parent == id)
        .filter_map(|(i, _)| stop_of.get(&(i as u32)).copied())
        .collect()
}

fn expand_frequencies(freq_rows: &[(i32, i32, i32)], stop_count: usize, feed_id: &str, totals: &mut FreqTotals) -> Result<Vec<i32>> {
    let mut trip_total = 0usize;
    let mut out = Vec::new();
    for &(start_s, end_s, headway) in freq_rows {
        ensure!(
            start_s >= 0 && end_s > start_s && end_s <= gtfs::MAX_FREQ_END_SECS && headway >= 1,
            "{feed_id}: invalid frequency window ({start_s}..{end_s} step {headway})"
        );
        let count = ((i64::from(end_s) - i64::from(start_s) - 1) / i64::from(headway) + 1) as usize;
        trip_total = trip_total.saturating_add(count);
        ensure!(
            trip_total <= gtfs::MAX_FREQ_DEPARTURES_PER_TRIP,
            "{feed_id}: trip frequency expansion ({trip_total}) exceeds {} limit",
            gtfs::MAX_FREQ_DEPARTURES_PER_TRIP
        );
        totals.departures = totals.departures.saturating_add(count);
        ensure!(
            totals.departures <= gtfs::MAX_FREQ_DEPARTURES_PER_FEED,
            "{feed_id}: total frequency expansion ({}) exceeds {} limit",
            totals.departures,
            gtfs::MAX_FREQ_DEPARTURES_PER_FEED
        );
        let added_stops = count.checked_mul(stop_count).context("frequency expansion stop-times overflow")?;
        totals.stop_times = totals
            .stop_times
            .checked_add(added_stops)
            .filter(|&n| n <= MAX_FREQ_EXPANDED_STOP_TIMES)
            .with_context(|| format!("{feed_id}: expanded frequency stop-times exceed {MAX_FREQ_EXPANDED_STOP_TIMES} limit"))?;
        out.extend((start_s..end_s).step_by(headway as usize));
    }
    Ok(out)
}

fn find_root(uf: &mut [u32], mut x: u32) -> u32 {
    while uf[x as usize] != x {
        uf[x as usize] = uf[uf[x as usize] as usize];
        x = uf[x as usize];
    }
    x
}

fn day_id(day_index: &mut HashMap<Days, u32>, sets: &mut Vec<Days>, d: Days) -> u32 {
    *day_index.entry(d).or_insert_with(|| {
        sets.push(d);
        sets.len() as u32 - 1
    })
}

fn index_stop_routes(tables: &mut Tables) {
    let mut per_stop: Vec<Vec<[u32; 2]>> = vec![Vec::new(); tables.stops.len()];
    for (r, route) in tables.routes.iter().enumerate() {
        for pos in 0..route.n_stops {
            per_stop[tables.route_stop[(route.stops_at + pos) as usize] as usize].push([r as u32, pos]);
        }
    }
    tables.stop_routes_at.push(0);
    for v in per_stop {
        tables.stop_routes.extend(v);
        tables.stop_routes_at.push(tables.stop_routes.len() as u32);
    }
}

impl Builder {
    /// A timetable whose day 0 is the day before `date`.
    pub fn new(date: NaiveDate) -> Result<Builder> {
        let first_day = date.pred_opt().context("date before NaiveDate::MIN")?;
        first_day
            .checked_add_days(chrono::Days::new(DAYS as u64 - 1))
            .context("timetable window past NaiveDate::MAX")?;
        let t0 = first_day.and_hms_opt(0, 0, 0).context("invalid midnight")?.and_utc().timestamp();
        Ok(Builder {
            first_day,
            t0,
            strings: Interner::new(),
            stops: Vec::new(),
            stop_of: Vec::new(),
            lines: Vec::new(),
            patterns: Vec::new(),
            pattern_index: HashMap::new(),
            variants: Vec::new(),
            gtfs_trip_id: Vec::new(),
            stop_rules: HashMap::new(),
            trip_rules: Vec::new(),
            block_next: HashMap::new(),
            entrances: HashMap::new(),
            shapes: HashMap::new(),
            time_zones: Vec::new(),
            feeds: Vec::new(),
            bike_rules: Vec::new(),
            left_out: Vec::new(),
        })
    }

    pub fn last_day(&self) -> NaiveDate {
        self.first_day
            .checked_add_days(chrono::Days::new(DAYS as u64 - 1))
            .expect("validated in Builder::new")
    }

    fn tz_index(&mut self, tz: chrono_tz::Tz) -> u16 {
        let name = tz.name().to_string();
        match self.time_zones.iter().position(|t| *t == name) {
            Some(i) => i as u16,
            None => {
                self.time_zones.push(name);
                (self.time_zones.len() - 1) as u16
            }
        }
    }

    /// Reads one feed and adds its trips; the feed's rows are dropped after.
    pub fn add(&mut self, src: &Source) -> Result<()> {
        self.add_checked(src, || {})
    }

    fn add_checked(&mut self, src: &Source, after_hash: impl FnOnce()) -> Result<()> {
        let e = src.entry;
        let started = std::time::Instant::now();
        let stamp_before = feed_stamp(&src.path).with_context(|| format!("inspecting {}", src.path.display()))?;
        let sha = sha256_file(&src.path).with_context(|| format!("hashing {}", src.path.display()))?;
        let updated_at = source_updated_at(&src.path)?;
        after_hash();
        let opts = gtfs::Options {
            first: self.first_day,
            last: self.last_day(),
            exclude: e.exclude_files.iter().cloned().collect(),
        };
        let mut f = gtfs::load(&src.path, &e.id, &opts).with_context(|| format!("reading {}", e.id))?;
        ensure!(
            feed_stamp(&src.path).with_context(|| format!("re-checking {}", src.path.display()))? == stamp_before,
            "{}: feed {} changed while reading",
            e.id,
            src.path.display()
        );
        let build_date = self.first_day.succ_opt().context("build_date out of range")?;
        if let Some(last) = f.last_date.filter(|&d| d < build_date) {
            eprintln!("{}: calendar ended {last}, before {build_date}; left out", e.id);
            self.left_out.push(json!({"id": e.id, "validTo": last.to_string()}));
            return Ok(());
        }
        let fi = self.feeds.len() as u16;
        let n_times = f.stop_times.len();
        let rules = bikes::FeedRules::compile(&e.bikes)?;
        self.add_feed(&mut f, fi, e, &rules)?;
        // Shapes, for the patterns that have one, streamed from the zip.
        let wanted: HashSet<String> = self
            .patterns
            .iter()
            .filter_map(|p| p.shape.clone())
            .filter(|(fid, _)| *fid == fi)
            .map(|(_, s)| s)
            .collect();
        let wanted_ref: HashSet<&str> = wanted.iter().map(String::as_str).collect();
        if !wanted.is_empty() {
            for (k, v) in gtfs::shapes(&src.path, &wanted_ref, &opts.exclude)? {
                self.shapes.insert((fi, k), v);
            }
            ensure!(
                feed_stamp(&src.path).with_context(|| format!("re-checking {}", src.path.display()))? == stamp_before,
                "{}: feed {} changed while reading shapes",
                e.id,
                src.path.display()
            );
        }
        let agency_name = f.agencies.first().map(|a| a.name.trim()).unwrap_or("");
        let feed_name = if !e.name.is_empty() {
            e.name.as_str()
        } else if !agency_name.is_empty() {
            agency_name
        } else {
            e.id.as_str()
        };
        let credit = if !e.licence.credit.is_empty() { e.licence.credit.as_str() } else { feed_name };
        self.feeds.push(json!({
            "id": e.id,
            "name": feed_name,
            "url": e.url,
            "sha256": sha,
            "validFrom": f.first_date.map(|d| d.to_string()),
            "validTo": f.last_date.map(|d| d.to_string()),
            "licence": {"kind": e.licence.kind, "url": e.licence.url, "commercial": e.licence.commercial},
            "credit": credit,
            "clients": e.clients,
            // "url" above is the download address; the credit's link is creditUrl.
            "creditUrl": e.credit_url(),
            "notice": e.notice,
            "updatedAt": updated_at,
            "warnings": f.warnings,
            "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        }));
        self.bike_rules.push(serde_json::to_value(&e.bikes)?);
        eprintln!(
            "{}: {} stops, {} trips, {} stop times read in {:.1} s; {} quirks",
            e.id,
            f.stops.len(),
            f.trips.len(),
            n_times,
            started.elapsed().as_secs_f64(),
            f.warnings.values().sum::<usize>()
        );
        Ok(())
    }

    fn collect_feed_stops(&mut self, f: &Feed, fi: u16, e: &Entry) -> (HashMap<u32, u32>, Vec<bool>) {
        let tzs: Vec<u16> = f.agencies.iter().map(|a| self.tz_index(a.tz)).collect();
        let excluded: Vec<bool> = f.agencies.iter().map(|a| e.exclude_agencies.contains(&a.id)).collect();
        // Stops anyone can board: stops and platforms with coordinates.
        let parents: HashMap<&str, u8> = f.stops.iter().filter(|s| s.location_type == 1).map(|s| (s.id.as_str(), s.wheelchair)).collect();
        let mut stop_of = HashMap::new();
        for (si, s) in f.stops.iter().enumerate() {
            if !gtfs::valid_wgs84(s.lat, s.lon) {
                continue;
            }
            if s.location_type == 2 && !s.parent.is_empty() && (s.lat.abs() > 1e-6 || s.lon.abs() > 1e-6) {
                self.entrances.entry(format!("{}/{}", e.id, s.parent)).or_default().push([s.lon, s.lat]);
            }
            if s.location_type != 0 || (s.lat.abs() < 1e-6 && s.lon.abs() < 1e-6) {
                continue;
            }
            let tz = match s.tz {
                Some(tz) => self.tz_index(tz),
                None => tzs[0],
            };
            stop_of.insert(si as u32, self.stops.len() as u32);
            let name = if e.names.title_case { crate::names::title(&s.name) } else { s.name.clone() };
            let name = crate::names::stop(&name);
            self.stops.push(RawStop {
                lon: s.lon,
                lat: s.lat,
                name: self.strings.get(&name),
                gtfs: self.strings.get(&s.id),
                feed: fi,
                tz,
                wheelchair: if s.wheelchair == 0 {
                    parents.get(s.parent.as_str()).copied().unwrap_or(0)
                } else {
                    s.wheelchair
                },
                parent: if s.parent.is_empty() {
                    String::new()
                } else {
                    format!("{}/{}", e.id, s.parent)
                },
                norm: normalise(&s.name),
            });
        }
        (stop_of, excluded)
    }

    fn intern_line(&mut self, f: &Feed, ctx: &FeedCtx<'_>, route_idx: u32, mode: u8, line_of: &mut HashMap<u32, u32>) -> u32 {
        *line_of.entry(route_idx).or_insert_with(|| {
            let route = &f.routes[route_idx as usize];
            let agency = &f.agencies[route.agency as usize];
            let static_bikes = ctx.rules.static_answer(mode, &agency.id);
            self.lines.push(LineRec {
                name: self.strings.get(&line_name(mode, &route.short, &route.long)),
                short: self.strings.get(if route.short.is_empty() { &route.long } else { &route.short }),
                long: self.strings.get(&route.long),
                agency: self.strings.get(&agency.name),
                agency_id: self.strings.get(&agency.id),
                gtfs: self.strings.get(&route.id),
                color: colour(&route.color),
                text: colour(&route.text_color),
                feed: ctx.fi,
                mode,
                bikes: static_bikes,
            });
            self.lines.len() as u32 - 1
        })
    }

    fn intern_pattern(&mut self, line: u32, seq: Vec<(u32, u8)>, shape: Option<(u16, String)>) -> u32 {
        let n = self.patterns.len() as u32;
        let key = (line, seq);
        match self.pattern_index.get(&key) {
            Some(&p) => {
                if self.patterns[p as usize].shape.is_none() {
                    self.patterns[p as usize].shape = shape;
                }
                p
            }
            None => {
                self.patterns.push(Pattern {
                    line,
                    stops: key.1.clone(),
                    shape,
                });
                self.pattern_index.insert(key, n);
                n
            }
        }
    }

    fn push_trip_variants(&mut self, services: &[NaiveDate], spec: &VariantSpec, starts: &[i32]) -> usize {
        let mut added = 0usize;
        for &start in starts {
            let mut by_dep: HashMap<u32, (Days, Days)> = HashMap::new();
            for &d in services {
                let abs = day_origin(spec.tz, d) + i64::from(start) - self.t0;
                let day = abs.div_euclid(86_400);
                if !(0..DAYS as i64).contains(&day) {
                    continue;
                }
                let entry = by_dep.entry(abs.rem_euclid(86_400) as u32).or_insert(([0; DAYS / 64], [0; DAYS / 64]));
                entry.0[day as usize / 64] |= 1 << (day % 64);
                let original = (d - self.first_day).num_days();
                if (0..DAYS as i64).contains(&original) {
                    entry.1[original as usize / 64] |= 1 << (original % 64);
                }
            }
            for (first_dep, (days, dates)) in by_dep {
                added += 1;
                self.variants.push(Variant {
                    pattern: spec.pattern,
                    provenance: tt::Provenance {
                        dates,
                        start: start as u32,
                        zone: spec.zone,
                        timing: spec.timing,
                    },
                    first_dep,
                    profile: spec.profile.clone(),
                    days,
                    bikes: spec.bikes,
                    wheelchair: spec.wheelchair,
                    headsign: spec.headsign,
                    gtfs: spec.gtfs,
                });
            }
        }
        added
    }

    fn add_feed_trips(&mut self, f: &mut Feed, ctx: &FeedCtx<'_>) -> Result<FeedTripStats> {
        let mut line_of: HashMap<u32, u32> = HashMap::new();
        let gtfs_base = self.gtfs_trip_id.len() as u32;
        for t in &f.trips {
            self.gtfs_trip_id.push(self.strings.get(&t.id));
        }
        let mut variants = 0usize;
        let (mut dropped_times, mut out_mode, mut phone_only) = (0usize, 0usize, 0usize);
        let freq: HashMap<u32, Vec<(i32, i32, i32)>> = f.frequencies.iter().fold(HashMap::new(), |mut m, x| {
            m.entry(x.trip).or_default().push((x.start, x.end, x.headway));
            m
        });
        let approximate: HashSet<u32> = f.frequencies.iter().filter(|x| !x.exact).map(|x| x.trip).collect();
        let mut freq_totals = FreqTotals::default();
        let mut blocks: HashMap<(u32, u32), Vec<BlockTrip>> = HashMap::new();
        let rows = std::mem::take(&mut f.stop_times);
        let mut i = 0;
        while i < rows.len() {
            let t = rows[i].trip;
            let mut j = i;
            while j < rows.len() && rows[j].trip == t {
                j += 1;
            }
            let trip_rows = &rows[i..j];
            i = j;
            let trip = &f.trips[t as usize];
            let route = &f.routes[trip.route as usize];
            if ctx.excluded[route.agency as usize] {
                continue;
            }
            let mode = bikes::mode(route.rtype);
            if mode == bikes::OUT {
                out_mode += 1;
                continue;
            }
            let Some(all_times) = times(trip_rows) else {
                dropped_times += 1;
                continue;
            };
            let mut seq: Vec<(u32, u8)> = Vec::with_capacity(trip_rows.len());
            let mut tms: Vec<(i32, i32)> = Vec::with_capacity(trip_rows.len());
            let mut headsign = 0u32;
            for (r, &tm) in trip_rows.iter().zip(&all_times) {
                let Some(&s) = ctx.stop_of.get(&r.stop) else { continue };
                // Boarding by phone or arrangement only (pickup 2) isn't offered.
                let board = matches!(r.pickup, 0 | 3);
                let alight = matches!(r.drop, 0 | 3);
                if r.pickup == 2 {
                    phone_only += 1;
                }
                seq.push((s, (u8::from(board) * tt::BOARD) | (u8::from(alight) * tt::ALIGHT)));
                tms.push(tm);
                if headsign == 0 && r.headsign != 0 {
                    headsign = self.strings.get(&crate::names::headsign(&f.headsigns[r.headsign as usize]));
                }
            }
            if seq.len() < 2 {
                continue;
            }
            let stop_count = seq.len();
            if !trip.headsign.is_empty() {
                headsign = self.strings.get(&crate::names::headsign(&trip.headsign));
            }
            let line = self.intern_line(f, ctx, trip.route, mode, &mut line_of);
            let shape = (trip.shape != 0).then(|| (ctx.fi, f.shape_ids[trip.shape as usize].clone()));
            let pattern = self.intern_pattern(line, seq, shape);
            let tz = f.agency_of_route(trip.route).tz;
            let dep0 = tms[0].1;
            let profile: Vec<u32> = tms.iter().flat_map(|&(a, d)| [(a - dep0).max(0) as u32, (d - dep0).max(0) as u32]).collect();
            let starts = match freq.get(&t) {
                Some(freq_rows) => expand_frequencies(freq_rows, stop_count, &ctx.entry.id, &mut freq_totals)?,
                None => vec![dep0],
            };
            if trip.block != 0 && !freq.contains_key(&t) {
                blocks.entry((trip.block, trip.service)).or_default().push((
                    dep0,
                    t,
                    trip_rows[0].stop,
                    trip_rows[trip_rows.len() - 1].stop,
                    all_times[all_times.len() - 1].0,
                ));
            }
            let headsign = if headsign == 0 {
                self.stops[self.pattern_stops_last(pattern) as usize].name
            } else {
                headsign
            };
            let timing = if approximate.contains(&t) {
                2
            } else if freq.contains_key(&t) {
                1
            } else {
                0
            };
            let spec = VariantSpec {
                pattern,
                tz,
                zone: self.tz_index(tz),
                timing,
                profile,
                bikes: trip.bikes,
                wheelchair: trip.wheelchair,
                headsign,
                gtfs: gtfs_base + t,
            };
            variants += self.push_trip_variants(&f.services[trip.service as usize], &spec, &starts);
        }
        f.warn("trips whose times go back or are missing at an end (dropped)", dropped_times);
        f.warn("trips of modes left out (coaches, long-distance, booked)", out_mode);
        f.warn("stop times boarded by phone only (not offered)", phone_only);
        f.warn("trips repeated by frequencies", freq.len());
        Ok(FeedTripStats { gtfs_base, blocks, variants })
    }

    fn link_feed_blocks(&mut self, f: &mut Feed, gtfs_base: u32, blocks: HashMap<(u32, u32), Vec<BlockTrip>>) {
        // Blocks: the next trip of the block on the same service day, where it
        // starts where this one ends (by stop or station) and not before.
        let parent = |s: u32| -> &str { &f.stops[s as usize].parent };
        let mut continued = 0;
        for mut trips in blocks.into_values() {
            trips.sort_unstable();
            for w in trips.windows(2) {
                let (a, b) = (w[0], w[1]);
                let same = a.3 == b.2 || (!parent(a.3).is_empty() && parent(a.3) == parent(b.2));
                if same && b.0 >= a.4 && b.0 - a.4 <= 3600 {
                    self.block_next.insert(gtfs_base + a.1, gtfs_base + b.1);
                    continued += 1;
                }
            }
        }
        f.warn("trips continuing as another (blocks)", continued);
    }

    fn add_feed_transfers(&mut self, f: &mut Feed, gtfs_base: u32, stop_of: &HashMap<u32, u32>) {
        let (mut by_stop, mut by_trip, mut by_route) = (0, 0, 0);
        for x in &f.transfers {
            if let (Some(a), Some(b)) = (x.from_trip, x.to_trip) {
                by_trip += 1;
                for p in x.from_stop.map(|s| expand_stop(&f.stops, stop_of, s)).unwrap_or_else(|| vec![NONE]) {
                    for q in x.to_stop.map(|s| expand_stop(&f.stops, stop_of, s)).unwrap_or_else(|| vec![NONE]) {
                        self.trip_rules.push(TripRule {
                            from: gtfs_base + a,
                            to: gtfs_base + b,
                            kind: u32::from(x.kind),
                            min: x.min.unwrap_or(0),
                            from_stop: p,
                            to_stop: q,
                        });
                    }
                }
            } else if x.from_route.is_some() || x.to_route.is_some() {
                by_route += 1;
            } else if let (Some(a), Some(b)) = (x.from_stop, x.to_stop) {
                // A rule naming a station applies to each of its stops.
                let aa = expand_stop(&f.stops, stop_of, a);
                let bb = expand_stop(&f.stops, stop_of, b);
                for &p in &aa {
                    for &q in &bb {
                        by_stop += 1;
                        self.stop_rules.insert((p, q), (x.kind, x.min.unwrap_or(0)));
                    }
                }
            }
        }
        f.warn("transfer rules between stops", by_stop);
        f.warn("transfer rules between trips", by_trip);
        f.warn("transfer rules between routes (not used yet)", by_route);
    }

    fn add_feed(&mut self, f: &mut Feed, fi: u16, e: &Entry, rules: &bikes::FeedRules) -> Result<()> {
        let (stop_of, excluded) = self.collect_feed_stops(f, fi, e);
        let ctx = FeedCtx {
            fi,
            entry: e,
            rules,
            stop_of: &stop_of,
            excluded: &excluded,
        };
        let stats = self.add_feed_trips(f, &ctx)?;
        self.link_feed_blocks(f, stats.gtfs_base, stats.blocks);
        self.add_feed_transfers(f, stats.gtfs_base, &stop_of);
        self.stop_of.push(stop_of);
        eprintln!("{}: {} UTC trips", e.id, stats.variants);
        Ok(())
    }

    fn pattern_stops_last(&self, p: u32) -> u32 {
        self.patterns[p as usize].stops.last().map_or(0, |s| s.0)
    }

    fn order_stops(&self) -> (Vec<(u64, u32)>, Vec<u32>) {
        // Only stops some pattern uses.
        let mut used = vec![false; self.stops.len()];
        for p in &self.patterns {
            for &(s, _) in &p.stops {
                used[s as usize] = true;
            }
        }
        let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
        for (s, _) in self.stops.iter().zip(&used).filter(|x| *x.1) {
            lo = [lo[0].min(s.lon), lo[1].min(s.lat)];
            hi = [hi[0].max(s.lon), hi[1].max(s.lat)];
        }
        let mut order: Vec<(u64, u32)> = (0..self.stops.len() as u32)
            .filter(|&i| used[i as usize])
            .map(|i| {
                let s = &self.stops[i as usize];
                let x = ((s.lon - lo[0]) / (hi[0] - lo[0]).max(1e-9) * 65535.0) as u32;
                let y = ((s.lat - lo[1]) / (hi[1] - lo[1]).max(1e-9) * 65535.0) as u32;
                (hilbert(x, y), i)
            })
            .collect();
        order.sort_unstable();
        let mut new_of = vec![NONE; self.stops.len()];
        for (n, &(_, i)) in order.iter().enumerate() {
            new_of[i as usize] = n as u32;
        }
        (order, new_of)
    }

    fn build_stations(&self, order: &[(u64, u32)], new_of: &[u32], tables: &mut Tables) {
        // Stations: a GTFS parent; else stops of any feed within 100 m whose names match.
        let n = order.len();
        let mut uf: Vec<u32> = (0..n as u32).collect();
        let mut by_parent: HashMap<&str, u32> = HashMap::new();
        for &(_, i) in order {
            let s = &self.stops[i as usize];
            if !s.parent.is_empty() {
                let me = new_of[i as usize];
                match by_parent.get(s.parent.as_str()) {
                    Some(&o) => {
                        let (a, b) = (find_root(&mut uf, o), find_root(&mut uf, me));
                        uf[a as usize] = b;
                    }
                    None => {
                        by_parent.insert(&s.parent, me);
                    }
                }
            }
        }
        let cell = 0.002;
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for &(_, i) in order {
            let s = &self.stops[i as usize];
            grid.entry(((s.lat / cell).floor() as i32, (s.lon / cell).floor() as i32)).or_default().push(i);
        }
        for &(_, i) in order {
            let s = &self.stops[i as usize];
            if s.norm.is_empty() {
                continue;
            }
            let (cy, cx) = ((s.lat / cell).floor() as i32, (s.lon / cell).floor() as i32);
            for dy in -1..=1 {
                for dx in -1..=1 {
                    for &j in grid.get(&(cy + dy, cx + dx)).map_or(&[][..], |v| v) {
                        let o = &self.stops[j as usize];
                        if j > i && o.norm == s.norm && sidewinder_core::graph::haversine([s.lon, s.lat], [o.lon, o.lat]) <= 100.0 {
                            let (a, b) = (find_root(&mut uf, new_of[i as usize]), find_root(&mut uf, new_of[j as usize]));
                            uf[a as usize] = b;
                        }
                    }
                }
            }
        }
        let mut station_of_root: HashMap<u32, u32> = HashMap::new();
        let mut station_members: Vec<Vec<u32>> = Vec::new();
        for k in 0..n as u32 {
            let r = find_root(&mut uf, k);
            let st = *station_of_root.entry(r).or_insert_with(|| {
                station_members.push(Vec::new());
                station_members.len() as u32 - 1
            });
            station_members[st as usize].push(k);
        }
        tables.stops = order
            .iter()
            .map(|&(_, i)| {
                let s = &self.stops[i as usize];
                StopRec {
                    lon: (s.lon * 1e7).round() as i32,
                    lat: (s.lat * 1e7).round() as i32,
                    station: 0,
                    name: s.name,
                    gtfs: s.gtfs,
                    feed: s.feed,
                    tz: s.tz,
                    wheelchair: s.wheelchair,
                    reserved: [0; 3],
                }
            })
            .collect();
        for (st, members) in station_members.iter().enumerate() {
            let (mut x, mut y) = (0i64, 0i64);
            for &m in members {
                tables.stops[m as usize].station = st as u32;
                x += i64::from(tables.stops[m as usize].lon);
                y += i64::from(tables.stops[m as usize].lat);
            }
            // The station's name: its trains' stop, else its first (shortest name).
            let name = members
                .iter()
                .map(|&m| tables.stops[m as usize].name)
                .min_by_key(|&nm| self.strings.get_str(nm).len())
                .unwrap_or(0);
            tables.stations.push(StationRec {
                lon: (x / members.len() as i64) as i32,
                lat: (y / members.len() as i64) as i32,
                name,
                stops_at: tables.station_stops.len() as u32,
            });
            tables.station_stops.extend_from_slice(members);
        }
    }

    fn split_overtaking_chains(&self, mut members: Vec<usize>) -> Vec<Vec<usize>> {
        members.sort_by_key(|&i| (self.variants[i].first_dep, self.variants[i].gtfs));
        let overlap = |a: &Days, b: &Days| a.iter().zip(b).any(|(x, y)| x & y != 0);
        // Each chain stores trips alongside `prefix_max_last_arr[j]`, the
        // maximum end time (`first_dep + max(profile)`) among `0..=j`.
        // Scanning backwards stops once `prefix_max_last_arr[j] <= v.first_dep`:
        // every earlier trip finished before `v` departs and cannot be overtaken.
        let mut chains: Vec<(Vec<usize>, Vec<u32>)> = Vec::new();
        for m in members {
            let v = &self.variants[m];
            let passes = |(c, prefix_max_last_arr): &(Vec<usize>, Vec<u32>)| {
                for (&o, &max_end) in c.iter().zip(prefix_max_last_arr).rev() {
                    if max_end <= v.first_dep {
                        break;
                    }
                    let w = &self.variants[o];
                    if overlap(&w.days, &v.days) && w.profile.iter().zip(&v.profile).any(|(a, b)| v.first_dep + b < w.first_dep + a) {
                        return true;
                    }
                }
                false
            };
            let v_end = v.first_dep.saturating_add(v.profile.iter().copied().max().unwrap_or(0));
            match chains.iter_mut().find(|entry| !passes(entry)) {
                Some((c, prefix_max_last_arr)) => {
                    let prev = prefix_max_last_arr.last().copied().unwrap_or(0);
                    c.push(m);
                    prefix_max_last_arr.push(prev.max(v_end));
                }
                None => chains.push((vec![m], vec![v_end])),
            }
        }
        chains.into_iter().map(|(c, _)| c).collect()
    }

    fn build_routes_and_trips(&self, new_of: &[u32], tables: &mut Tables) -> usize {
        // Patterns into routes no trip overtakes in, on a day both run.
        let mut by_pattern: Vec<Vec<usize>> = vec![Vec::new(); self.patterns.len()];
        for (i, v) in self.variants.iter().enumerate() {
            by_pattern[v.pattern as usize].push(i);
        }
        let mut day_index: HashMap<Days, u32> = HashMap::new();
        let mut shape_index: HashMap<(u16, String), u32> = HashMap::new();
        tables.shape_at.push(0);
        let mut split = 0usize;
        for (k, members) in by_pattern.into_iter().enumerate() {
            if members.is_empty() {
                continue;
            }
            let chains = self.split_overtaking_chains(members);
            split += chains.len() - 1;
            let pattern = &self.patterns[k];
            let seq = &pattern.stops;
            // The pattern's shape, and where each stop falls on it.
            let (shape, at) = match &pattern.shape {
                Some(key) if self.shapes.contains_key(key) => {
                    let id = *shape_index.entry(key.clone()).or_insert_with(|| {
                        let pts = &self.shapes[key];
                        tables
                            .shape_pts
                            .extend(pts.iter().map(|p| [(p[0] * 1e7).round() as i32, (p[1] * 1e7).round() as i32]));
                        tables.shape_at.push(tables.shape_pts.len() as u32);
                        tables.shape_at.len() as u32 - 2
                    });
                    let pts = &self.shapes[key];
                    (
                        id,
                        stops_on_shape(pts, seq.iter().map(|&(s, _)| [self.stops[s as usize].lon, self.stops[s as usize].lat])),
                    )
                }
                _ => (NONE, vec![0; seq.len()]),
            };
            for chain in chains {
                let stops_at = tables.route_stop.len() as u32;
                let mut seen: HashMap<&[u32], u32> = HashMap::new();
                let trips_at = tables.trips.len() as u32;
                let mut union: Days = [0; DAYS / 64];
                for &m in &chain {
                    let v = &self.variants[m];
                    let profile = *seen.entry(&v.profile).or_insert_with(|| {
                        tables.profiles.extend_from_slice(&v.profile);
                        (tables.profiles.len() - v.profile.len()) as u32
                    });
                    for (u, d) in union.iter_mut().zip(&v.days) {
                        *u |= d;
                    }
                    tables.provenance.push(v.provenance);
                    tables.trips.push(TripRec {
                        first_dep: v.first_dep,
                        profile,
                        days: day_id(&mut day_index, &mut tables.day_sets, v.days),
                        headsign: v.headsign,
                        gtfs: v.gtfs,
                        next: NONE,
                        bikes: v.bikes,
                        wheelchair: v.wheelchair,
                        flags: 0,
                    });
                }
                for (i, &(s, fl)) in seq.iter().enumerate() {
                    tables.route_stop.push(new_of[s as usize]);
                    tables.route_flags.push(fl);
                    // maxdep is kept relative to first departure for the trip
                    // lookup: the largest departure offset at this stop.
                    tables
                        .route_maxdep
                        .push(chain.iter().map(|&m| self.variants[m].profile[2 * i + 1]).max().unwrap_or(0));
                    tables
                        .route_minarr
                        .push(chain.iter().map(|&m| self.variants[m].profile[2 * i]).min().unwrap_or(0));
                    tables.route_shape_at.push(at[i]);
                }
                tables.routes.push(RouteRec {
                    stops_at,
                    n_stops: seq.len() as u32,
                    trips_at,
                    n_trips: chain.len() as u32,
                    line: pattern.line,
                    shape,
                    days: day_id(&mut day_index, &mut tables.day_sets, union),
                });
            }
        }
        split
    }

    fn link_blocks(&self, tables: &mut Tables) -> usize {
        // Blocks: each trip's continuation, the trip of the next GTFS trip
        // that runs on a day this one does.
        let mut by_gtfs: HashMap<u32, Vec<u32>> = HashMap::new();
        for (ti, t) in tables.trips.iter().enumerate() {
            by_gtfs.entry(t.gtfs).or_default().push(ti as u32);
        }
        let mut linked = 0;
        for ti in 0..tables.trips.len() {
            let Some(next_gtfs) = self.block_next.get(&tables.trips[ti].gtfs) else {
                continue;
            };
            let days = tables.day_sets[tables.trips[ti].days as usize];
            if let Some(&n) = by_gtfs.get(next_gtfs).into_iter().flatten().find(|&&n| {
                let d = tables.day_sets[tables.trips[n as usize].days as usize];
                d.iter().zip(&days).any(|(a, b)| a & b != 0) && tables.trips[n as usize].first_dep >= tables.trips[ti].first_dep
            }) {
                tables.trips[ti].next = n;
                linked += 1;
            }
        }
        linked
    }

    fn finalize_rules_and_strings(&mut self, new_of: &[u32], tables: &mut Tables) -> StopRules {
        // Trip-to-trip rules name stops by the builder's numbers: renumber
        // them as the timetable's, and drop a rule at a stop no route uses.
        tables.trip_rules = std::mem::take(&mut self.trip_rules)
            .into_iter()
            .filter_map(|mut r| {
                for s in [&mut r.from_stop, &mut r.to_stop] {
                    if *s != NONE {
                        *s = new_of[*s as usize];
                        if *s == NONE {
                            return None;
                        }
                    }
                }
                Some(r)
            })
            .collect();
        tables.trip_rules.sort_unstable();
        tables.trip_rules.dedup();
        // Flags the search reads before looking up rules and blocks.
        let from: HashSet<u32> = tables.trip_rules.iter().map(|r| r.from).collect();
        let into: HashSet<u32> = tables.trip_rules.iter().map(|r| r.to).collect();
        let continued: HashSet<u32> = tables.trips.iter().map(|t| t.next).filter(|&n| n != NONE).collect();
        for (i, t) in tables.trips.iter_mut().enumerate() {
            if from.contains(&t.gtfs) {
                t.flags |= crate::raptor::RULES_FROM;
            }
            if into.contains(&t.gtfs) {
                t.flags |= crate::raptor::RULES_INTO;
            }
            if continued.contains(&(i as u32)) {
                t.flags |= crate::raptor::CONTINUED_FROM;
            }
        }
        tables.gtfs_trip_id = std::mem::take(&mut self.gtfs_trip_id);
        let stop_rules: StopRules = self
            .stop_rules
            .iter()
            .filter_map(|(&(a, b), &v)| {
                let (a, b) = (new_of[a as usize], new_of[b as usize]);
                (a != NONE && b != NONE).then_some(((a, b), v))
            })
            .collect();
        tables.str_offsets.push(0);
        for s in self.strings.iter() {
            tables.str_bytes.extend_from_slice(s.as_bytes());
            tables.str_offsets.push(tables.str_bytes.len() as u32);
        }
        stop_rules
    }

    /// The timetable, its stops numbered along a Hilbert curve. Links and
    /// footpaths are left empty for `link` to fill.
    pub fn finish(mut self, region: &str, date: NaiveDate) -> Result<(Tables, StopRules)> {
        let (order, new_of) = self.order_stops();
        let n = order.len();
        let mut tables = Tables {
            lines: std::mem::take(&mut self.lines),
            ..Default::default()
        };
        self.build_stations(&order, &new_of, &mut tables);
        let split = self.build_routes_and_trips(&new_of, &mut tables);
        let linked = self.link_blocks(&mut tables);
        index_stop_routes(&mut tables);
        let stop_rules = self.finalize_rules_and_strings(&new_of, &mut tables);
        // Coverage: cells with a stop served in the seven days from the build.
        let from = (date - self.first_day).num_days();
        tables.coverage = tables.view().coverage_rows(from);
        let valid_until = tt::valid_until(&self.feeds);
        tables.meta = json!({
            "format": tt::FORMAT,
            "region": region,
            "t0": self.t0,
            "firstDay": self.first_day.to_string(),
            "days": DAYS,
            "builtAt": sidewinder_core::graph::iso8601(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64),
            "validUntil": valid_until,
            "feeds": self.feeds,
            "leftOut": self.left_out,
            "bikeRules": self.bike_rules,
            "timeZones": self.time_zones,
            "stats": {
                "stops": n,
                "stations": tables.stations.len(),
                "lines": tables.lines.len(),
                "routes": tables.routes.len(),
                "patterns": self.patterns.len(),
                "routesSplitForOvertaking": split,
                "trips": tables.trips.len(),
                "profiles": tables.profiles.len(),
                "daySets": tables.day_sets.len(),
                "blocksLinked": linked,
                "shapes": tables.shape_at.len() - 1,
                "shapePoints": tables.shape_pts.len(),
            },
        });
        // Links, footpaths and change times come later.
        tables.stop_change = vec![0; n];
        tables.link_foot = vec![Default::default(); n];
        tables.link_bike = vec![Default::default(); n];
        tables.foot_out_at = vec![0; n + 1];
        tables.foot_in_at = vec![0; n + 1];
        Ok((tables, stop_rules))
    }

    /// Entrances by station, as the stop numbers of `finish` see them: kept
    /// for linking.
    pub fn take_entrances(&mut self) -> HashMap<String, Vec<[f64; 2]>> {
        std::mem::take(&mut self.entrances)
    }
}

/// Where each stop falls on a shape: the index of its nearest point, never
/// going back along the shape.
fn stops_on_shape(pts: &[[f64; 2]], stops: impl Iterator<Item = [f64; 2]>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut from = 0usize;
    let stops: Vec<[f64; 2]> = stops.collect();
    for (k, s) in stops.iter().enumerate() {
        // Look ahead no further than the next stop's nearest point would allow.
        let mut best = (f64::MAX, from);
        let remaining = stops.len() - k;
        let limit = pts.len().saturating_sub(remaining.saturating_sub(1)).max(from + 1).min(pts.len());
        for (i, p) in pts.iter().enumerate().take(limit).skip(from) {
            let d = (p[0] - s[0]).powi(2) * (s[1].to_radians().cos()).powi(2) + (p[1] - s[1]).powi(2);
            if d < best.0 {
                best = (d, i);
            }
        }
        out.push(best.1 as u32);
        from = best.1;
    }
    out
}

/// Optional fetch receipt beside gtfs.zip: last-good.json {"fetchedAt": ISO8601}.
/// A local feed without a receipt uses its filesystem modification time.
fn source_updated_at(path: &Path) -> Result<String> {
    let receipt = path.parent().unwrap_or(Path::new(".")).join("last-good.json");
    if receipt.exists() {
        let v: Value = serde_json::from_slice(&std::fs::read(receipt)?)?;
        if let Some(s) = v["fetchedAt"].as_str() {
            let t = chrono::DateTime::parse_from_rfc3339(s).context("last-good fetchedAt")?;
            return Ok(sidewinder_core::graph::iso8601(t.timestamp()));
        }
    }
    let modified = std::fs::metadata(path)?.modified()?.duration_since(std::time::UNIX_EPOCH)?;
    Ok(sidewinder_core::graph::iso8601(modified.as_secs() as i64))
}

#[derive(Debug, PartialEq, Eq)]
enum FeedStamp {
    File(FileStamp),
    Dir(Vec<(std::ffi::OsString, FileStamp)>),
}

#[derive(Debug, PartialEq, Eq)]
struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn file_stamp(meta: &std::fs::Metadata) -> FileStamp {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    FileStamp {
        #[cfg(unix)]
        dev: meta.dev(),
        #[cfg(unix)]
        ino: meta.ino(),
        len: meta.len(),
        modified: meta.modified().ok(),
    }
}

fn feed_stamp(path: &Path) -> Result<FeedStamp> {
    let meta = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.is_dir() {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            entries.push((entry.file_name(), file_stamp(&entry.metadata()?)));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        return Ok(FeedStamp::Dir(entries));
    }
    Ok(FeedStamp::File(file_stamp(&meta)))
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    if path.is_dir() {
        let mut entries: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if !ft.is_file() {
                continue;
            }
            entries.push((entry.file_name(), entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, file_path) in entries {
            let mut f = std::fs::File::open(&file_path)?;
            let meta = f.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let name_bytes = name.as_encoded_bytes();
            h.update((name_bytes.len() as u64).to_le_bytes());
            h.update(name_bytes);
            h.update(meta.len().to_le_bytes());
            let copied = std::io::copy(&mut f, &mut h)?;
            ensure!(copied == meta.len(), "file size changed while hashing {}", file_path.display());
        }
        return Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect());
    }
    let mut f = std::fs::File::open(path)?;
    let meta = f.metadata()?;
    let copied = std::io::copy(&mut f, &mut h)?;
    ensure!(copied == meta.len(), "file size changed while hashing {}", path.display());
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// A region's timetable from the ledger's feeds in `feed_dir` (`<id>/gtfs.zip`
/// each), linked to `g`. Feeds whose licence isn't recorded as allowing
/// commercial use are left out, unless `all` says otherwise.
pub fn region(ledger: &crate::ledger::Ledger, region: &str, feed_dir: &Path, g: &sidewinder_core::graph::Graph, date: NaiveDate, all: bool) -> Result<Tables> {
    region_optional(ledger, region, feed_dir, Some(g), date, all)
}

/// Build a timetable directly from one or more local GTFS `.zip` archives or
/// directories without a ledger file, optionally linked to `g`.
pub fn from_gtfs(paths: &[PathBuf], region: &str, g: Option<&sidewinder_core::graph::Graph>, date: NaiveDate) -> Result<Tables> {
    if paths.is_empty() {
        anyhow::bail!("at least one GTFS archive or directory is required");
    }
    let started = std::time::Instant::now();
    let mut b = Builder::new(date)?;
    let mut seen: HashMap<String, usize> = HashMap::new();
    for path in paths {
        let stem = path.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()).unwrap_or("feed");
        let base: String = stem
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        let base = if base.is_empty() { "feed".to_string() } else { base };
        let count = seen.entry(base.clone()).or_default();
        *count += 1;
        let id = if *count == 1 { base } else { format!("{base}-{count}") };
        let entry = Entry::local(id, region);
        b.add(&Source {
            entry: &entry,
            path: path.clone(),
        })?;
    }
    finish_and_link(b, region, g, date, started)
}

fn finish_and_link(mut b: Builder, region: &str, g: Option<&sidewinder_core::graph::Graph>, date: NaiveDate, started: std::time::Instant) -> Result<Tables> {
    let entrances = b.take_entrances();
    let (mut tables, stop_rules) = b.finish(region, date)?;
    let built = started.elapsed().as_secs_f64();
    // Keep every input needed to repeat linking without reading GTFS again.
    tables.meta["linkInputs"] = json!({
        "stopRules": stop_rules.iter().map(|(&(a, b), &(kind, min))| [a, b, u32::from(kind), min]).collect::<Vec<_>>(),
        "entrances": entrances,
    });
    let links = if let Some(g) = g {
        crate::link::link(&mut tables, g, &stop_rules, &entrances)?
    } else {
        serde_json::Value::Null
    };
    tables.meta["buildSeconds"] = json!((built * 10.0).round() / 10.0);
    eprintln!("{region}: {} built in {built:.1} s; links {links}", tables.meta["stats"]);
    Ok(tables)
}

/// Validate a feed without scanning a graph; link only the final regional build.
pub fn region_optional(
    ledger: &crate::ledger::Ledger,
    region: &str,
    feed_dir: &Path,
    g: Option<&sidewinder_core::graph::Graph>,
    date: NaiveDate,
    all: bool,
) -> Result<Tables> {
    let started = std::time::Instant::now();
    let mut b = Builder::new(date)?;
    let entries = ledger.region(region);
    if entries.is_empty() {
        anyhow::bail!("the ledger has no feeds for {region}");
    }
    for e in entries {
        if !e.live() && !all {
            eprintln!("{}: licence not recorded as allowing commercial use; left out", e.id);
            continue;
        }
        b.add(&Source {
            entry: e,
            path: {
                // A feed's zip, or (the test fixtures) a directory of its files.
                let zip = feed_dir.join(&e.id).join("gtfs.zip");
                if zip.exists() { zip } else { feed_dir.join(&e.id) }
            },
        })?;
    }
    finish_and_link(b, region, g, date, started)
}

#[cfg(test)]
mod source_tests {
    use super::*;
    #[test]
    fn source_date_uses_last_good_fetch_else_file_time() {
        let dir = std::env::temp_dir().join(format!("source-date-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gtfs.zip");
        std::fs::write(&path, []).unwrap();
        let modified = std::fs::metadata(&path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(source_updated_at(&path).unwrap(), sidewinder_core::graph::iso8601(modified as i64));
        std::fs::write(dir.join("last-good.json"), br#"{"fetchedAt":"2026-11-01T06:00:00Z"}"#).unwrap();
        assert_eq!(source_updated_at(&path).unwrap(), "2026-11-01T06:00:00Z");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn builder_new_rejects_min_and_max_dates_cleanly() {
        assert!(Builder::new(NaiveDate::MIN).is_err());
        assert!(Builder::new(NaiveDate::MAX).is_err());
    }

    #[test]
    fn sha256_file_handles_gtfs_dir_with_subdirectories_and_delimiters() {
        let dir = std::env::temp_dir().join(format!("sha-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("__MACOSX")).unwrap();
        std::fs::write(dir.join("__MACOSX/._agency.txt"), b"junk").unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("b.txt"), b"world").unwrap();

        let digest_ab = sha256_file(&dir).unwrap();
        assert_eq!(digest_ab.len(), 64);

        // Changing file boundaries ("hellow" + "orld" vs "hello" + "world") must change the digest.
        std::fs::write(dir.join("a.txt"), b"hellow").unwrap();
        std::fs::write(dir.join("b.txt"), b"orld").unwrap();
        let digest_shifted = sha256_file(&dir).unwrap();
        assert_ne!(digest_ab, digest_shifted);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_feed_rejects_excessive_expanded_frequency_stop_times() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut builder = Builder::new(date).unwrap();
        let entry = Entry::local("freq-stop-cap", "test");
        let rules = bikes::FeedRules::compile(&entry.bikes).unwrap();
        let stop_times: Vec<gtfs::StopTime> = (0..13_000u32)
            .map(|seq| gtfs::StopTime {
                trip: 0,
                seq,
                stop: seq % 2,
                arr: seq as i32 * 10,
                dep: seq as i32 * 10,
                headsign: 0,
                pickup: 0,
                drop: 0,
            })
            .collect();
        let mut feed = Feed {
            id: "freq-stop-cap".into(),
            agencies: vec![gtfs::Agency {
                id: "A".into(),
                name: "Agency".into(),
                tz: chrono_tz::UTC,
            }],
            stops: vec![
                gtfs::Stop {
                    id: "S1".into(),
                    name: "One".into(),
                    lat: 1.0,
                    lon: 1.0,
                    location_type: 0,
                    wheelchair: 0,
                    parent: String::new(),
                    tz: None,
                },
                gtfs::Stop {
                    id: "S2".into(),
                    name: "Two".into(),
                    lat: 1.01,
                    lon: 1.0,
                    location_type: 0,
                    wheelchair: 0,
                    parent: String::new(),
                    tz: None,
                },
            ],
            stop_index: HashMap::from([("S1".into(), 0), ("S2".into(), 1)]),
            routes: vec![gtfs::Route {
                id: "R1".into(),
                agency: 0,
                short: "1".into(),
                long: String::new(),
                rtype: 3,
                color: String::new(),
                text_color: String::new(),
            }],
            trips: vec![gtfs::Trip {
                id: "T1".into(),
                route: 0,
                service: 0,
                headsign: String::new(),
                bikes: 0,
                wheelchair: 0,
                block: 0,
                shape: 0,
            }],
            services: vec![vec![date]],
            stop_times,
            headsigns: vec![String::new()],
            blocks: vec![String::new()],
            shape_ids: vec![String::new()],
            transfers: Vec::new(),
            frequencies: vec![gtfs::Frequency {
                trip: 0,
                start: 0,
                end: 4000,
                headway: 1,
                exact: true,
            }],
            last_date: Some(date),
            first_date: Some(date),
            warnings: Default::default(),
        };
        let err = builder.add_feed(&mut feed, 0, &entry, &rules).unwrap_err();
        assert!(err.to_string().contains("50000000"), "{err}");
        assert!(builder.variants.is_empty());
    }

    #[test]
    fn builder_add_detects_feed_replaced_after_hashing() {
        let dir = std::env::temp_dir().join(format!("feed-toctou-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let feed_dir = dir.join("gtfs");
        std::fs::create_dir_all(&feed_dir).unwrap();
        std::fs::write(
            feed_dir.join("agency.txt"),
            "agency_id,agency_name,agency_url,agency_timezone\nA,Test,https://example.org,UTC\n",
        )
        .unwrap();
        std::fs::write(
            feed_dir.join("stops.txt"),
            "stop_id,stop_name,stop_lat,stop_lon\nS1,One,1.0,1.0\nS2,Two,1.01,1.0\n",
        )
        .unwrap();
        std::fs::write(feed_dir.join("routes.txt"), "route_id,agency_id,route_short_name,route_type\nR1,A,1,3\n").unwrap();
        std::fs::write(feed_dir.join("trips.txt"), "route_id,service_id,trip_id\nR1,SVC,T1\n").unwrap();
        std::fs::write(
            feed_dir.join("stop_times.txt"),
            "trip_id,arrival_time,departure_time,stop_id,stop_sequence\nT1,08:00:00,08:00:00,S1,1\nT1,08:10:00,08:10:00,S2,2\n",
        )
        .unwrap();
        std::fs::write(
            feed_dir.join("calendar.txt"),
            "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nSVC,1,1,1,1,1,1,1,20261101,20261110\n",
        )
        .unwrap();

        let date = NaiveDate::from_ymd_opt(2026, 11, 2).unwrap();
        let entry = Entry::local("toctou", "test");
        let src = Source {
            entry: &entry,
            path: feed_dir.clone(),
        };
        let mut builder = Builder::new(date).unwrap();
        let err = builder
            .add_checked(&src, || {
                // Swap a file mid-build (after sha256_file, before gtfs::load finishes).
                std::fs::write(feed_dir.join("routes.txt"), "route_id,agency_id,route_short_name,route_type\nR1,A,999,3\n").unwrap();
            })
            .unwrap_err();
        assert!(err.to_string().contains("changed while reading"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn overtaking_pairs_separated_by_more_than_64_interleaved_trips_split_into_routes() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut builder = Builder::new(date).unwrap();
        for (i, (lon, lat)) in [(1.0, 1.0), (1.01, 1.0)].into_iter().enumerate() {
            let name = builder.strings.get(&format!("Stop {i}"));
            let gtfs = builder.strings.get(&format!("S{i}"));
            builder.stops.push(RawStop {
                lon,
                lat,
                name,
                gtfs,
                feed: 0,
                tz: 0,
                wheelchair: 0,
                parent: String::new(),
                norm: format!("stop {i}"),
            });
        }
        builder.lines.push(LineRec::default());
        builder.patterns.push(Pattern {
            line: 0,
            stops: vec![(0, tt::BOARD | tt::ALIGHT), (1, tt::BOARD | tt::ALIGHT)],
            shape: None,
        });

        let day_a: Days = [1, 0];
        let day_b: Days = [2, 0];
        let mut next_gtfs = 0u32;
        let mut push_variant = |first_dep: u32, dur: u32, days: Days| {
            builder.variants.push(Variant {
                pattern: 0,
                provenance: tt::Provenance::default(),
                first_dep,
                profile: vec![0, 0, dur, dur],
                days,
                bikes: 0,
                wheelchair: 0,
                headsign: 0,
                gtfs: next_gtfs,
            });
            next_gtfs += 1;
        };

        // Slow trip on day_a: departs 1000, arrives 6000.
        push_variant(1000, 5000, day_a);
        // 70 fast trips (> 64) on disjoint day_b, all departing between 1010 and 1700.
        for i in 0..70u32 {
            push_variant(1010 + i * 10, 100, day_b);
        }
        // Fast trip on day_a departing at 2000 and arriving at 2100: overtakes the
        // slow trip from >64 slots earlier, so it must split into a second route.
        push_variant(2000, 100, day_a);
        // Trip on day_a departing at 6000 (after slow trip finished): no overtaking,
        // stays in the first route.
        push_variant(6000, 100, day_a);

        let (tables, _) = builder.finish("test", date).unwrap();
        assert_eq!(tables.routes.len(), 2);
        assert_eq!(tables.meta["stats"]["routesSplitForOvertaking"], 1);

        // Verify exact FIFO monotonicity on every route across overlapping days.
        for route in &tables.routes {
            let trips = &tables.trips[route.trips_at as usize..(route.trips_at + route.n_trips) as usize];
            for (i, w) in trips.iter().enumerate() {
                let wd = tables.day_sets[w.days as usize];
                let wp = &tables.profiles[w.profile as usize..w.profile as usize + (route.n_stops as usize) * 2];
                for v in &trips[i + 1..] {
                    let vd = tables.day_sets[v.days as usize];
                    if wd.iter().zip(&vd).any(|(a, b)| a & b != 0) {
                        let vp = &tables.profiles[v.profile as usize..v.profile as usize + (route.n_stops as usize) * 2];
                        for (&a, &b) in wp.iter().zip(vp) {
                            assert!(v.first_dep + b >= w.first_dep + a, "FIFO violated in route");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn add_feed_skips_non_finite_and_out_of_range_stop_coords() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut builder = Builder::new(date).unwrap();
        let entry = Entry::local("bad-coords", "test");
        let rules = bikes::FeedRules::compile(&entry.bikes).unwrap();
        let mut feed = Feed {
            id: "bad-coords".into(),
            agencies: vec![gtfs::Agency {
                id: "A".into(),
                name: "Agency".into(),
                tz: chrono_tz::UTC,
            }],
            stops: vec![
                gtfs::Stop {
                    id: "S_OK1".into(),
                    name: "Ok 1".into(),
                    lat: 45.5,
                    lon: -122.6,
                    location_type: 0,
                    wheelchair: 0,
                    parent: String::new(),
                    tz: None,
                },
                gtfs::Stop {
                    id: "S_OK2".into(),
                    name: "Ok 2".into(),
                    lat: 45.51,
                    lon: -122.61,
                    location_type: 0,
                    wheelchair: 0,
                    parent: String::new(),
                    tz: None,
                },
                gtfs::Stop {
                    id: "S_NAN".into(),
                    name: "Nan".into(),
                    lat: f64::NAN,
                    lon: -122.6,
                    location_type: 0,
                    wheelchair: 0,
                    parent: String::new(),
                    tz: None,
                },
                gtfs::Stop {
                    id: "S_INF".into(),
                    name: "Inf".into(),
                    lat: f64::INFINITY,
                    lon: -122.6,
                    location_type: 0,
                    wheelchair: 0,
                    parent: String::new(),
                    tz: None,
                },
                gtfs::Stop {
                    id: "S_NEGINF".into(),
                    name: "NegInf".into(),
                    lat: 45.5,
                    lon: f64::NEG_INFINITY,
                    location_type: 0,
                    wheelchair: 0,
                    parent: String::new(),
                    tz: None,
                },
                gtfs::Stop {
                    id: "S_OOR".into(),
                    name: "OutOfRange".into(),
                    lat: 999.0,
                    lon: -122.6,
                    location_type: 2,
                    wheelchair: 0,
                    parent: "STN".into(),
                    tz: None,
                },
            ],
            stop_index: HashMap::from([
                ("S_OK1".into(), 0),
                ("S_OK2".into(), 1),
                ("S_NAN".into(), 2),
                ("S_INF".into(), 3),
                ("S_NEGINF".into(), 4),
                ("S_OOR".into(), 5),
            ]),
            routes: vec![gtfs::Route {
                id: "R1".into(),
                agency: 0,
                short: "1".into(),
                long: String::new(),
                rtype: 3,
                color: String::new(),
                text_color: String::new(),
            }],
            trips: vec![gtfs::Trip {
                id: "T1".into(),
                route: 0,
                service: 0,
                headsign: String::new(),
                bikes: 0,
                wheelchair: 0,
                block: 0,
                shape: 0,
            }],
            services: vec![vec![date]],
            stop_times: vec![
                gtfs::StopTime {
                    trip: 0,
                    seq: 1,
                    stop: 0,
                    arr: 3600,
                    dep: 3600,
                    headsign: 0,
                    pickup: 0,
                    drop: 0,
                },
                gtfs::StopTime {
                    trip: 0,
                    seq: 2,
                    stop: 2,
                    arr: 3900,
                    dep: 3900,
                    headsign: 0,
                    pickup: 0,
                    drop: 0,
                },
                gtfs::StopTime {
                    trip: 0,
                    seq: 3,
                    stop: 1,
                    arr: 4200,
                    dep: 4200,
                    headsign: 0,
                    pickup: 0,
                    drop: 0,
                },
            ],
            headsigns: vec![String::new()],
            blocks: vec![String::new()],
            shape_ids: vec![String::new()],
            transfers: Vec::new(),
            frequencies: Vec::new(),
            last_date: Some(date),
            first_date: Some(date),
            warnings: Default::default(),
        };
        builder.add_feed(&mut feed, 0, &entry, &rules).unwrap();
        assert_eq!(builder.stops.len(), 2);
        assert!(builder.entrances.is_empty());
        let (tables, _) = builder.finish("test", date).unwrap();
        assert_eq!(tables.stops.len(), 2);
        for s in &tables.stops {
            assert_ne!(s.lat, 0);
            assert_ne!(s.lon, 0);
            assert!((-900_000_000..=900_000_000).contains(&s.lat));
            assert!((-1_800_000_000..=1_800_000_000).contains(&s.lon));
        }
    }
}
