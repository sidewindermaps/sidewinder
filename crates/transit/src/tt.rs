//! The timetable file: flat arrays of plain numbers in the graph's sections
//! format, magic `SWTRNS04`, memory-mapped and read in place. `Tables` owns
//! them while they're built; `Timetable` and `MappedTimetable` read them.
//!
//! Times are seconds. A trip's times are seconds after the UTC midnight of a
//! day it runs, and the days are a bit set from day 0 (the UTC day before the
//! build) for `DAYS` days.

use anyhow::{Context, Result, bail, ensure};
use bytemuck::{Pod, Zeroable};
use serde_json::Value;
use sidewinder_core::sections::MappedSections;
use std::path::Path;

pub const MAGIC: &[u8; 8] = b"SWTRNS04";
pub const FORMAT: u32 = 4;
pub const DAYS: usize = 128;
pub type Days = [u64; DAYS / 64];
pub const NONE: u32 = u32::MAX;
/// Day index of the build date relative to `t0` (day 0 is the UTC day before the build).
pub const COVERAGE_FROM_DAY: i64 = 1;
/// Number of days from the build date counted toward timetable coverage.
pub const COVERAGE_DAYS: i64 = 7;

/// Two-audience 7-day served-stop coverage computed in a single pass over routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudienceCoverage {
    /// Parallel to `Timetable::routes`: whether each route belongs to a public feed.
    pub public_routes: Vec<bool>,
    /// 0.1° run-length rows for all served stops (internal audience).
    pub internal: Vec<[i32; 3]>,
    /// 0.1° run-length rows for stops served by public routes (public audience).
    pub public: Vec<[i32; 3]>,
}

/// Bitmask of the `COVERAGE_DAYS` (7) days starting at `from`.
fn coverage_mask(from: i64) -> Days {
    let mut mask = [0u64; DAYS / 64];
    for day in from..from + COVERAGE_DAYS {
        if (0..DAYS as i64).contains(&day) {
            mask[day as usize / 64] |= 1u64 << (day % 64);
        }
    }
    mask
}

/// Earliest `validTo` date across built `feeds` (`YYYY-MM-DD`), matching what
/// `build` writes into `meta["validUntil"]`. Stale feeds whose calendars ended
/// before the build date were already excluded into `meta["leftOut"]`.
pub fn valid_until<'a>(feeds: impl IntoIterator<Item = &'a Value>) -> Option<String> {
    feeds
        .into_iter()
        .filter_map(|f| f.get("validTo").and_then(Value::as_str))
        .min()
        .map(str::to_string)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct StopRec {
    /// 10⁻⁷ degrees, as the graph's.
    pub lon: i32,
    pub lat: i32,
    pub station: u32,
    pub name: u32,
    /// The feed's stop_id, a string.
    pub gtfs: u32,
    pub feed: u16,
    /// Index into the meta's time zones.
    pub tz: u16,
    /// GTFS wheelchair_boarding: 0 unknown, 1 yes, 2 no.
    pub wheelchair: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct StationRec {
    pub lon: i32,
    pub lat: i32,
    pub name: u32,
    /// Its stops: station_stops[stops_at..next station's stops_at].
    pub stops_at: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct LineRec {
    /// What riders call it ("Bus 13", "MetroLink Red Line").
    pub name: u32,
    pub short: u32,
    pub long: u32,
    /// The agency's name, and its GTFS id.
    pub agency: u32,
    pub agency_id: u32,
    pub gtfs: u32,
    /// 0x01RRGGBB; 0 for none.
    pub color: u32,
    pub text: u32,
    pub feed: u16,
    pub mode: u8,
    /// For trips whose feed doesn't say: bikes::YES, NO, UNKNOWN or RULES.
    pub bikes: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct RouteRec {
    pub stops_at: u32,
    pub n_stops: u32,
    pub trips_at: u32,
    pub n_trips: u32,
    pub line: u32,
    /// Index into the shapes; NONE for straight lines between stops.
    pub shape: u32,
    /// The union of its trips' days, an index into day_sets.
    pub days: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct TripRec {
    /// Seconds after the UTC midnight of a day it runs.
    pub first_dep: u32,
    /// Offset in `profiles` of its (arrival, departure) offsets, a pair a stop.
    pub profile: u32,
    pub days: u32,
    pub headsign: u32,
    /// Its GTFS trip, numbered across the timetable's feeds (`gtfs_trip_id`).
    pub gtfs: u32,
    /// The trip it continues as (a block), or NONE.
    pub next: u32,
    /// GTFS bikes_allowed (bikes::UNKNOWN, YES, NO).
    pub bikes: u8,
    pub wheelchair: u8,
    pub flags: u16,
}

/// Optional provenance parallel to trips. Dates are days since the Unix epoch;
/// the bitset is relative to the UTC date of t0, but denotes original GTFS dates.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default)]
pub struct Provenance {
    pub dates: Days,
    pub start: u32,
    pub zone: u16,
    /// 0 scheduled, 1 exact frequency, 2 approximate frequency.
    pub timing: u16,
}

/// Where a stop meets the map: a point on a stretch (its segment and the
/// share along it), and the extra walk from there to the stop (inside a
/// station, or across a gap to the street).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct LinkRec {
    pub edge: u32,
    pub seg: u32,
    pub t: f32,
    /// Seconds on foot from the stretch to the stop, at 5 km/h.
    pub extra: u16,
    /// Metres from the stop to the point on the stretch, at most 65,535.
    pub dist: u16,
}

impl Default for LinkRec {
    fn default() -> Self {
        LinkRec {
            edge: NONE,
            seg: 0,
            t: 0.0,
            extra: 0,
            dist: 0,
        }
    }
}

impl LinkRec {
    pub fn linked(&self) -> bool {
        self.edge != NONE
    }
}

/// A feed's rule between two trips (transfers.txt with trip ids).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TripRule {
    pub from: u32,
    pub to: u32,
    /// GTFS: 1 timed, 2 minimum, 3 forbidden, 4 stay seated, 5 change vehicles.
    pub kind: u32,
    pub min: u32,
    pub from_stop: u32,
    pub to_stop: u32,
}

/// Bit 0: boarding allowed; bit 1: alighting allowed.
pub const BOARD: u8 = 1;
pub const ALIGHT: u8 = 2;

/// Everything in a timetable file, owned, as it's built.
#[derive(Default, Clone)]
pub struct Tables {
    pub meta: Value,
    pub stops: Vec<StopRec>,
    /// Seconds to change at the same stop after a ride.
    pub stop_change: Vec<u16>,
    pub stations: Vec<StationRec>,
    pub station_stops: Vec<u32>,
    pub lines: Vec<LineRec>,
    pub routes: Vec<RouteRec>,
    pub route_stop: Vec<u32>,
    pub route_flags: Vec<u8>,
    pub route_maxdep: Vec<u32>,
    pub route_minarr: Vec<u32>,
    /// Where each route stop falls on its route's shape (a point index).
    pub route_shape_at: Vec<u32>,
    pub trips: Vec<TripRec>,
    pub provenance: Vec<Provenance>,
    pub profiles: Vec<u32>,
    pub day_sets: Vec<Days>,
    pub stop_routes_at: Vec<u32>,
    pub stop_routes: Vec<[u32; 2]>,
    pub foot_out_at: Vec<u32>,
    pub foot_out: Vec<[u32; 2]>,
    /// Parallel to foot_out: 0 routed, 1 station, 2 street crossing.
    pub foot_kind: Vec<u8>,
    pub foot_in_at: Vec<u32>,
    pub foot_in: Vec<[u32; 2]>,
    pub trip_rules: Vec<TripRule>,
    pub link_foot: Vec<LinkRec>,
    pub local_foot: Vec<LinkRec>,
    pub link_bike: Vec<LinkRec>,
    pub local_bike: Vec<LinkRec>,
    pub shape_at: Vec<u32>,
    pub shape_pts: Vec<[i32; 2]>,
    /// Per GTFS trip (across feeds): its trip_id, a string.
    pub gtfs_trip_id: Vec<u32>,
    pub str_offsets: Vec<u32>,
    pub str_bytes: Vec<u8>,
    pub coverage: Vec<[i32; 3]>,
}

macro_rules! sections {
    ($m:ident) => {
        $m!(stops, StopRec);
        $m!(stop_change, u16);
        $m!(stations, StationRec);
        $m!(station_stops, u32);
        $m!(lines, LineRec);
        $m!(routes, RouteRec);
        $m!(route_stop, u32);
        $m!(route_flags, u8);
        $m!(route_maxdep, u32);
        $m!(route_minarr, u32);
        $m!(route_shape_at, u32);
        $m!(trips, TripRec);
        $m!(provenance, Provenance);
        $m!(profiles, u32);
        $m!(day_sets, Days);
        $m!(stop_routes_at, u32);
        $m!(stop_routes, [u32; 2]);
        $m!(foot_out_at, u32);
        $m!(foot_out, [u32; 2]);
        $m!(foot_kind, u8);
        $m!(foot_in_at, u32);
        $m!(foot_in, [u32; 2]);
        $m!(trip_rules, TripRule);
        $m!(link_foot, LinkRec);
        $m!(local_foot, LinkRec);
        $m!(link_bike, LinkRec);
        $m!(local_bike, LinkRec);
        $m!(shape_at, u32);
        $m!(shape_pts, [i32; 2]);
        $m!(gtfs_trip_id, u32);
        $m!(str_offsets, u32);
        $m!(str_bytes, u8);
        $m!(coverage, [i32; 3]);
    };
}

/// A timetable, read in place.
#[derive(Clone, Copy)]
pub struct Timetable<'a> {
    pub meta: &'a Value,
    pub stops: &'a [StopRec],
    pub stop_change: &'a [u16],
    pub stations: &'a [StationRec],
    pub station_stops: &'a [u32],
    pub lines: &'a [LineRec],
    pub routes: &'a [RouteRec],
    pub route_stop: &'a [u32],
    pub route_flags: &'a [u8],
    pub route_maxdep: &'a [u32],
    pub route_minarr: &'a [u32],
    pub route_shape_at: &'a [u32],
    pub trips: &'a [TripRec],
    pub provenance: &'a [Provenance],
    pub profiles: &'a [u32],
    pub day_sets: &'a [Days],
    pub stop_routes_at: &'a [u32],
    pub stop_routes: &'a [[u32; 2]],
    pub foot_out_at: &'a [u32],
    pub foot_out: &'a [[u32; 2]],
    pub foot_kind: &'a [u8],
    pub foot_in_at: &'a [u32],
    pub foot_in: &'a [[u32; 2]],
    pub trip_rules: &'a [TripRule],
    pub link_foot: &'a [LinkRec],
    pub local_foot: &'a [LinkRec],
    pub link_bike: &'a [LinkRec],
    pub local_bike: &'a [LinkRec],
    pub shape_at: &'a [u32],
    pub shape_pts: &'a [[i32; 2]],
    pub gtfs_trip_id: &'a [u32],
    pub str_offsets: &'a [u32],
    pub str_bytes: &'a [u8],
    pub coverage: &'a [[i32; 3]],
    /// Unix seconds of day 0's UTC midnight.
    pub t0: i64,
}

impl Tables {
    /// Copy a checked timetable for re-linking on a new map.
    pub fn from_view(tt: &Timetable<'_>) -> Self {
        let mut tables = Self {
            meta: tt.meta.clone(),
            ..Self::default()
        };
        macro_rules! copy {
            ($name:ident, $t:ty) => {
                tables.$name = tt.$name.to_vec();
            };
        }
        sections!(copy);
        tables
    }

    pub fn view(&self) -> Timetable<'_> {
        Timetable {
            meta: &self.meta,
            stops: &self.stops,
            stop_change: &self.stop_change,
            stations: &self.stations,
            station_stops: &self.station_stops,
            lines: &self.lines,
            routes: &self.routes,
            route_stop: &self.route_stop,
            route_flags: &self.route_flags,
            route_maxdep: &self.route_maxdep,
            route_minarr: &self.route_minarr,
            route_shape_at: &self.route_shape_at,
            trips: &self.trips,
            provenance: &self.provenance,
            profiles: &self.profiles,
            day_sets: &self.day_sets,
            stop_routes_at: &self.stop_routes_at,
            stop_routes: &self.stop_routes,
            foot_out_at: &self.foot_out_at,
            foot_out: &self.foot_out,
            foot_kind: &self.foot_kind,
            foot_in_at: &self.foot_in_at,
            foot_in: &self.foot_in,
            trip_rules: &self.trip_rules,
            link_foot: &self.link_foot,
            local_foot: &self.local_foot,
            link_bike: &self.link_bike,
            local_bike: &self.local_bike,
            shape_at: &self.shape_at,
            shape_pts: &self.shape_pts,
            gtfs_trip_id: &self.gtfs_trip_id,
            str_offsets: &self.str_offsets,
            str_bytes: &self.str_bytes,
            coverage: &self.coverage,
            t0: self.meta["t0"].as_i64().unwrap_or(0),
        }
    }

    /// Writes the file; returns its size. An existing file is replaced
    /// atomically (written beside it, then renamed).
    pub fn write(&self, path: &Path) -> Result<u64> {
        let meta = serde_json::to_vec(&self.meta)?;
        let graph_id: [u8; 16] = match self.meta["map"]["graph_id"].as_str() {
            Some(hex) => sidewinder_core::graph::parse_graph_id_hex(hex).context("invalid meta.map.graph_id")?,
            None => [0u8; 16],
        };
        let mut secs: Vec<(&str, &[u8])> = vec![("meta", &meta), ("graph_id", &graph_id)];
        macro_rules! push {
            ($name:ident, $t:ty) => {
                if stringify!($name) != "provenance" || !self.$name.is_empty() {
                    secs.push((stringify!($name), bytemuck::cast_slice::<$t, u8>(&self.$name)));
                }
            };
        }
        sections!(push);
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let pid = std::process::id();
        let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("timetable");
        let mut writer = None;
        let mut tmp = std::path::PathBuf::new();
        for _ in 0..16 {
            let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tmp = path.with_file_name(format!("{base}.tmp.{pid}.{seq}"));
            match sidewinder_core::sections::Writer::new(&tmp, MAGIC, secs.len()) {
                Ok(w) => {
                    writer = Some(w);
                    break;
                }
                Err(e)
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        let mut w = writer.context("could not allocate unique temp file for timetable")?;
        let res = (|| -> Result<u64> {
            for &(name, bytes) in &secs {
                w.write(name, bytes)?;
            }
            let size = w.finish()?;
            std::fs::rename(&tmp, path)?;
            Ok(size)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }
}

fn cast_from_mapped<'a, T: Pod>(secs: &'a MappedSections, name: &str) -> Result<&'a [T]> {
    let bytes = secs.get(name).with_context(|| format!("no {name} section"))?;
    if bytes.is_empty() {
        return Ok(&[]);
    }
    bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("section {name}: {e:?}"))
}

fn cast_from_map<T: Pod>(found: &std::collections::HashMap<String, &'static [u8]>, name: &str) -> Result<&'static [T]> {
    let bytes = found.get(name).copied().with_context(|| format!("no {name} section"))?;
    if bytes.is_empty() {
        return Ok(&[]);
    }
    bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("section {name}: {e:?}"))
}

fn view_from_mapped<'a>(secs: &'a MappedSections, meta: &'a Value) -> Result<Timetable<'a>> {
    let mut tt = Timetable::empty(meta);
    tt.t0 = meta["t0"].as_i64().context("no t0")?;
    macro_rules! get {
        ($name:ident, $t:ty) => {
            tt.$name = if matches!(stringify!($name), "local_foot" | "local_bike" | "provenance") && secs.get(stringify!($name)).is_none() {
                &[]
            } else {
                cast_from_mapped::<$t>(secs, stringify!($name))?
            };
        };
    }
    sections!(get);
    Ok(tt)
}

/// An owned, memory-mapped timetable backed by `Arc<Mmap>` (no leaked mapping).
pub struct MappedTimetable {
    secs: MappedSections,
    meta: Value,
}

impl MappedTimetable {
    /// Opens, validates, and maps a timetable file without leaking its mapping.
    pub fn load(path: &Path) -> Result<MappedTimetable> {
        let secs = MappedSections::open(path, MAGIC)?;
        let meta: Value = serde_json::from_slice(secs.get("meta").context("no meta section")?)?;
        if meta["format"].as_u64() != Some(u64::from(FORMAT)) {
            bail!("{}: timetable format {} isn't {FORMAT}", path.display(), meta["format"]);
        }
        let id_bytes = secs.get("graph_id").with_context(|| format!("{}: no graph_id section", path.display()))?;
        ensure!(id_bytes.len() == 16, "{}: invalid graph_id length ({})", path.display(), id_bytes.len());
        if let Some(hex) = meta["map"]["graph_id"].as_str() {
            let expected = sidewinder_core::graph::parse_graph_id_hex(hex).context("invalid meta map.graph_id")?;
            ensure!(id_bytes == expected, "{}: graph_id section disagrees with meta", path.display());
        }
        let tt = view_from_mapped(&secs, &meta)?;
        tt.check()?;
        Ok(MappedTimetable { secs, meta })
    }

    /// Borrows a `Timetable` view tied to this mapping's lifetime.
    pub fn view(&self) -> Timetable<'_> {
        view_from_mapped(&self.secs, &self.meta).expect("already validated on load")
    }

    /// Validates that this timetable was linked against `g`.
    pub fn check_graph(&self, g: &sidewinder_core::graph::Graph) -> Result<()> {
        let id_bytes = self.secs.get("graph_id").context("no graph_id section")?;
        ensure!(id_bytes == g.graph_id, "timetable graph_id does not match graph");
        self.view().check_graph(g)
    }
}

impl Timetable<'static> {
    /// Maps a timetable file for long-lived server state. Validates every
    /// section and invariant before retaining the mapping so failed loads
    /// never leak.
    pub fn load(path: &Path) -> Result<Timetable<'static>> {
        let mapped = MappedTimetable::load(path)?;
        let MappedTimetable { secs, meta } = mapped;
        let found = secs.into_leaked();
        let meta: &'static Value = Box::leak(Box::new(meta));
        let mut tt = Timetable::empty(meta);
        tt.t0 = meta["t0"].as_i64().context("no t0")?;
        macro_rules! get {
            ($name:ident, $t:ty) => {
                tt.$name = if matches!(stringify!($name), "local_foot" | "local_bike" | "provenance") && !found.contains_key(stringify!($name)) {
                    &[]
                } else {
                    cast_from_map::<$t>(&found, stringify!($name))?
                };
            };
        }
        sections!(get);
        Ok(tt)
    }
}

impl<'a> Timetable<'a> {
    fn empty(meta: &'a Value) -> Timetable<'a> {
        Timetable {
            meta,
            stops: &[],
            stop_change: &[],
            stations: &[],
            station_stops: &[],
            lines: &[],
            routes: &[],
            route_stop: &[],
            route_flags: &[],
            route_maxdep: &[],
            route_minarr: &[],
            route_shape_at: &[],
            trips: &[],
            provenance: &[],
            profiles: &[],
            day_sets: &[],
            stop_routes_at: &[],
            stop_routes: &[],
            foot_out_at: &[],
            foot_out: &[],
            foot_kind: &[],
            foot_in_at: &[],
            foot_in: &[],
            trip_rules: &[],
            link_foot: &[],
            local_foot: &[],
            link_bike: &[],
            local_bike: &[],
            shape_at: &[],
            shape_pts: &[],
            gtfs_trip_id: &[],
            str_offsets: &[],
            str_bytes: &[],
            coverage: &[],
            t0: 0,
        }
    }

    /// Main-network link and, when present, a nearby island link. Footpaths
    /// deliberately read only link_foot instead.
    pub fn stop_links(&self, s: u32, bike: bool) -> impl Iterator<Item = LinkRec> + '_ {
        let (main, local) = if bike {
            (self.link_bike, self.local_bike)
        } else {
            (self.link_foot, self.local_foot)
        };
        std::iter::once(main[s as usize]).chain(local.get(s as usize).copied()).filter(|l| l.linked())
    }

    /// Validates that this timetable was linked against `g` (exact `graph_id`,
    /// stretch count, and valid edge/segment link targets).
    pub fn check_graph(&self, g: &sidewinder_core::graph::Graph) -> Result<()> {
        let got = self.meta["map"]["graph_id"].as_str().context("timetable meta missing map.graph_id")?;
        let want = g.graph_id_hex();
        ensure!(got == want, "timetable graph_id ({got}) does not match graph ({want})");
        ensure!(
            self.meta["map"]["stretches"].as_u64() == Some(g.n_edges() as u64),
            "timetable stretches ({}) does not match graph ({})",
            self.meta["map"]["stretches"],
            g.n_edges()
        );
        for l in self.link_foot.iter().chain(self.link_bike).chain(self.local_foot).chain(self.local_bike) {
            if l.linked() {
                let edge = l.edge as usize;
                ensure!(edge < g.n_edges(), "timetable link edge {edge} out of range ({})", g.n_edges());
                let n_pts = g.edge_points(edge).len();
                ensure!(
                    (l.seg as usize).checked_add(1).is_some_and(|next| next < n_pts),
                    "timetable link segment {} out of range for edge {edge} ({n_pts} points)",
                    l.seg
                );
                ensure!(l.t.is_finite() && (0.0..=1.0).contains(&l.t), "timetable link t {} out of range", l.t);
            }
        }
        Ok(())
    }

    /// The lengths agree with each other, so reading never goes out of bounds.
    pub fn check(&self) -> Result<()> {
        for (i, r) in self.routes.iter().enumerate() {
            ensure!(
                r.n_stops <= u32::from(u16::MAX),
                "route {i} has {} stops, exceeding {} limit",
                r.n_stops,
                u16::MAX
            );
        }
        let n = self.stops.len();
        let feeds_ok = self.lines.is_empty()
            || self.meta["feeds"]
                .as_array()
                .is_some_and(|feeds| self.lines.iter().all(|l| (l.feed as usize) < feeds.len()));
        let ok = (self.provenance.is_empty() || self.provenance.len() == self.trips.len())
            && self
                .provenance
                .iter()
                .all(|p| p.timing <= 2 && (p.zone as usize) < self.meta["timeZones"].as_array().map_or(0, Vec::len))
            && feeds_ok
            && self.stop_change.len() == n
            && self.stop_routes_at.len() == n + 1
            && self.foot_kind.len() == self.foot_out.len()
            && self.foot_kind.iter().all(|&k| k <= 2)
            && self.foot_out_at.len() == n + 1
            && self.foot_in_at.len() == n + 1
            && self.link_foot.len() == n
            && (self.local_foot.is_empty() || self.local_foot.len() == n)
            && self.link_bike.len() == n
            && (self.local_bike.is_empty() || self.local_bike.len() == n)
            && self.route_flags.len() == self.route_stop.len()
            && self.route_maxdep.len() == self.route_stop.len()
            && self.route_minarr.len() == self.route_stop.len()
            && self.route_shape_at.len() == self.route_stop.len()
            && self.stop_routes_at.last().is_some_and(|&l| l as usize == self.stop_routes.len())
            && self.foot_out_at.last().is_some_and(|&l| l as usize == self.foot_out.len())
            && self.foot_in_at.last().is_some_and(|&l| l as usize == self.foot_in.len())
            && self.str_offsets.last().is_some_and(|&l| l as usize == self.str_bytes.len())
            && self.shape_at.last().is_some_and(|&l| l as usize == self.shape_pts.len())
            && self.stations.windows(2).all(|w| w[0].stops_at <= w[1].stops_at)
            && self.stations.iter().all(|s| (s.stops_at as usize) <= self.station_stops.len())
            && self.station_stops.iter().all(|&s| (s as usize) < n)
            && self.routes.iter().all(|r| {
                r.n_stops > 0
                    && r.stops_at.checked_add(r.n_stops).is_some_and(|end| end as usize <= self.route_stop.len())
                    && r.trips_at.checked_add(r.n_trips).is_some_and(|end| end as usize <= self.trips.len())
                    && (r.line as usize) < self.lines.len()
                    && (r.days as usize) < self.day_sets.len()
                    && (r.shape == NONE || (r.shape as usize) + 1 < self.shape_at.len())
            })
            && self
                .trips
                .iter()
                .all(|t| (t.days as usize) < self.day_sets.len() && (t.gtfs as usize) < self.gtfs_trip_id.len())
            && self.route_stop.iter().all(|&s| (s as usize) < n)
            && self.stops.iter().all(|s| (s.station as usize) < self.stations.len());
        let offsets = |v: &[u32]| v.first() == Some(&0) && v.windows(2).all(|w| w[0] <= w[1]);
        let edges = self.meta["map"]["stretches"].as_u64();
        let contents = offsets(self.str_offsets)
            && offsets(self.shape_at)
            && offsets(self.stop_routes_at)
            && offsets(self.foot_out_at)
            && offsets(self.foot_in_at)
            && self
                .stop_routes
                .iter()
                .all(|&[r, p]| self.routes.get(r as usize).is_some_and(|r| p < r.n_stops))
            && self.foot_out.iter().chain(self.foot_in).all(|&[s, _]| (s as usize) < n)
            && self
                .link_foot
                .iter()
                .chain(self.link_bike)
                .chain(self.local_foot)
                .chain(self.local_bike)
                .all(|l| !l.linked() || edges.is_some_and(|n| u64::from(l.edge) < n) && l.t.is_finite() && (0.0..=1.0).contains(&l.t))
            && self.trips.iter().all(|t| t.next == NONE || (t.next as usize) < self.trips.len())
            && self
                .trip_rules
                .iter()
                .all(|r| [r.from_stop, r.to_stop].iter().all(|&s| s == NONE || (s as usize) < n));
        if !ok || !contents {
            bail!("a timetable whose sections don't agree");
        }
        // Every trip's profile fits within the profiles.
        for r in self.routes {
            let trips_end = r.trips_at.checked_add(r.n_trips).context("route trips overflow")? as usize;
            let span = (r.n_stops as usize).checked_mul(2).context("route stops overflow")?;
            for t in &self.trips[r.trips_at as usize..trips_end] {
                if (t.profile as usize).checked_add(span).is_none_or(|end| end > self.profiles.len()) {
                    bail!("a trip's times past the end of the profiles");
                }
            }
        }
        Ok(())
    }

    pub fn str(&self, id: u32) -> &'a str {
        let i = id as usize;
        if i + 1 >= self.str_offsets.len() {
            return "";
        }
        std::str::from_utf8(&self.str_bytes[self.str_offsets[i] as usize..self.str_offsets[i + 1] as usize]).unwrap_or("")
    }

    /// Accessibility of a ride's vehicle and boarding/alighting platforms.
    pub fn step_free(&self, trip: u32, from: u32, to: u32) -> &'static str {
        let values = [
            self.trips[trip as usize].wheelchair,
            self.stops[from as usize].wheelchair,
            self.stops[to as usize].wheelchair,
        ];
        if values.contains(&2) {
            "no"
        } else if values.iter().all(|&v| v == 1) {
            "yes"
        } else {
            "unknown"
        }
    }

    pub fn coord(&self, stop: u32) -> [f64; 2] {
        let s = &self.stops[stop as usize];
        [f64::from(s.lon) * 1e-7, f64::from(s.lat) * 1e-7]
    }

    pub fn route_stops(&self, r: u32) -> &'a [u32] {
        let r = &self.routes[r as usize];
        &self.route_stop[r.stops_at as usize..(r.stops_at + r.n_stops) as usize]
    }

    pub fn stop_routes(&self, s: u32) -> &'a [[u32; 2]] {
        &self.stop_routes[self.stop_routes_at[s as usize] as usize..self.stop_routes_at[s as usize + 1] as usize]
    }

    pub fn foot_out(&self, s: u32) -> &'a [[u32; 2]] {
        &self.foot_out[self.foot_out_at[s as usize] as usize..self.foot_out_at[s as usize + 1] as usize]
    }

    pub fn foot_in(&self, s: u32) -> &'a [[u32; 2]] {
        &self.foot_in[self.foot_in_at[s as usize] as usize..self.foot_in_at[s as usize + 1] as usize]
    }

    pub fn station_stops(&self, st: u32) -> &'a [u32] {
        let a = self.stations[st as usize].stops_at as usize;
        let b = self.stations.get(st as usize + 1).map_or(self.station_stops.len(), |s| s.stops_at as usize);
        &self.station_stops[a..b]
    }

    pub fn line_of(&self, route: u32) -> &'a LineRec {
        &self.lines[self.routes[route as usize].line as usize]
    }

    pub fn runs(&self, trip: u32, day: i64) -> bool {
        (0..DAYS as i64).contains(&day) && self.day_sets[self.trips[trip as usize].days as usize][day as usize / 64] & (1 << (day % 64)) != 0
    }

    pub fn route_runs(&self, route: u32, day: i64) -> bool {
        (0..DAYS as i64).contains(&day) && self.day_sets[self.routes[route as usize].days as usize][day as usize / 64] & (1 << (day % 64)) != 0
    }

    /// Arrival and departure (seconds after t0) of a trip on a day at its
    /// route's i-th stop. Every time the search reads comes through here, so
    /// realtime can change it in one place (docs/TRANSIT.md, "Realtime").
    #[inline]
    pub fn at(&self, trip: u32, day: i64, i: usize) -> (i64, i64) {
        let t = &self.trips[trip as usize];
        let base = day * 86_400 + i64::from(t.first_dep);
        let p = t.profile as usize + 2 * i;
        (base + i64::from(self.profiles[p]), base + i64::from(self.profiles[p + 1]))
    }

    /// The earliest trip of `route` leaving its i-th stop at or after `t` that
    /// `ok` accepts: (trip, day, departure). Looks at trips of today and the
    /// two days before (which may still be running past 24:00), and the next
    /// UTC day when nothing earlier departs before its midnight.
    pub fn earliest(&self, route: u32, i: usize, t: i64, mut ok: impl FnMut(u32, i64, i64) -> bool) -> Option<(u32, i64, i64)> {
        let r = &self.routes[route as usize];
        let maxdep = i64::from(self.route_maxdep[r.stops_at as usize + i]);
        let trips = &self.trips[r.trips_at as usize..(r.trips_at + r.n_trips) as usize];
        let mut best: Option<(u32, i64, i64)> = None;
        let today = t.div_euclid(86_400);
        for offset in [0, -1, -2, 1] {
            if offset == 1 && !best.is_none_or(|b| b.2 >= (today + 1) * 86_400) {
                continue;
            }
            let day = today + offset;
            if !(0..DAYS as i64).contains(&day) || !self.route_runs(route, day) {
                continue;
            }
            let local = t - day * 86_400;
            if local - maxdep >= 86_400 {
                continue;
            }
            let from = if local <= 0 {
                0
            } else {
                trips.partition_point(|x| i64::from(x.first_dep) + maxdep < local)
            };
            for (k, x) in trips.iter().enumerate().skip(from) {
                let j = r.trips_at + k as u32;
                if let Some(b) = best
                    && day * 86_400 + i64::from(x.first_dep) > b.2
                {
                    break;
                }
                if !self.runs(j, day) {
                    continue;
                }
                let dep = self.at(j, day, i).1;
                if dep >= t && ok(j, day, dep) {
                    if best.is_none_or(|b| dep < b.2) {
                        best = Some((j, day, dep));
                    }
                    break;
                }
            }
        }
        best
    }

    /// The latest trip of `route` arriving at its i-th stop at or before `t`
    /// that `ok` accepts: (trip, day, arrival). Trips of today and the two
    /// days before.
    pub fn latest(&self, route: u32, i: usize, t: i64, mut ok: impl FnMut(u32, i64, i64) -> bool) -> Option<(u32, i64, i64)> {
        let r = &self.routes[route as usize];
        let minarr = i64::from(self.route_minarr[r.stops_at as usize + i]);
        let trips = &self.trips[r.trips_at as usize..(r.trips_at + r.n_trips) as usize];
        let mut best: Option<(u32, i64, i64)> = None;
        let today = t.div_euclid(86_400);
        for back in 0..=2 {
            let day = today - back;
            if !(0..DAYS as i64).contains(&day) || !self.route_runs(route, day) {
                continue;
            }
            let local = t - day * 86_400;
            // Trips whose earliest arrival here is after t can't be in time.
            let to = trips.partition_point(|x| i64::from(x.first_dep) + minarr <= local);
            for k in (0..to).rev() {
                let j = r.trips_at + k as u32;
                if !self.runs(j, day) {
                    continue;
                }
                let arr = self.at(j, day, i).0;
                if let Some(b) = best
                    && arr <= b.2
                {
                    break;
                }
                if arr <= t && ok(j, day, arr) {
                    best = Some((j, day, arr));
                    break;
                }
            }
        }
        best
    }

    /// The feed's rule between two GTFS trips, if it has one.
    pub fn trip_rule(&self, from_gtfs: u32, to_gtfs: u32) -> Option<&'a TripRule> {
        let i = self.trip_rules.partition_point(|r| (r.from, r.to) < (from_gtfs, to_gtfs));
        self.trip_rules.get(i).filter(|r| r.from == from_gtfs && r.to == to_gtfs)
    }

    pub fn trip_rule_at(&self, from: u32, to: u32, from_stop: u32, to_stop: u32) -> Option<&'a TripRule> {
        let i = self.trip_rules.partition_point(|r| (r.from, r.to) < (from, to));
        self.trip_rules[i..]
            .iter()
            .take_while(|r| (r.from, r.to) == (from, to))
            .find(|r| (r.from_stop == NONE || r.from_stop == from_stop) && (r.to_stop == NONE || r.to_stop == to_stop))
    }

    pub fn has_rules_from(&self, from_gtfs: u32) -> bool {
        let i = self.trip_rules.partition_point(|r| r.from < from_gtfs);
        self.trip_rules.get(i).is_some_and(|r| r.from == from_gtfs)
    }

    /// Unix seconds of a time the search counts from t0.
    pub fn unix(&self, t: i64) -> i64 {
        self.t0 + t
    }

    pub fn tz(&self, stop: u32) -> chrono_tz::Tz {
        let i = self.stops[stop as usize].tz as usize;
        self.meta["timeZones"][i].as_str().and_then(|s| s.parse().ok()).unwrap_or(chrono_tz::UTC)
    }

    /// Run-length 0.1° coverage rows for stops served in the seven days
    /// starting at `from` (all routes). Shared by build and load.
    pub fn coverage_rows(&self, from: i64) -> Vec<[i32; 3]> {
        self.coverage_pass(from, None::<fn(u16) -> bool>).internal
    }

    /// Single pass over `routes` computing per-route public membership and
    /// 7-day served-stop coverage rows for both internal (all routes) and
    /// public (routes whose feed satisfies `is_public_feed`) audiences.
    pub fn coverage_by_audience(&self, from: i64, is_public_feed: impl FnMut(u16) -> bool) -> AudienceCoverage {
        self.coverage_pass(from, Some(is_public_feed))
    }

    fn coverage_pass(&self, from: i64, mut is_public_feed: Option<impl FnMut(u16) -> bool>) -> AudienceCoverage {
        const INTERNAL: u8 = 1;
        const PUBLIC: u8 = 2;
        let mask = coverage_mask(from);
        let mut public_routes = Vec::with_capacity(if is_public_feed.is_some() { self.routes.len() } else { 0 });
        let mut served = vec![0u8; self.stops.len()];
        let mut all_public = true;
        for r in self.routes {
            let is_public = match is_public_feed.as_mut() {
                Some(f) => {
                    let ok = f(self.lines[r.line as usize].feed);
                    public_routes.push(ok);
                    all_public &= ok;
                    ok
                }
                None => false,
            };
            let d = &self.day_sets[r.days as usize];
            if d.iter().zip(&mask).any(|(a, b)| a & b != 0) {
                let bit = if is_public { INTERNAL | PUBLIC } else { INTERNAL };
                for &s in &self.route_stop[r.stops_at as usize..(r.stops_at + r.n_stops) as usize] {
                    served[s as usize] |= bit;
                }
            }
        }
        let rows_for = |flag: u8| {
            let coords: Vec<[i32; 2]> = self
                .stops
                .iter()
                .zip(&served)
                .filter(|&(_, &bits)| bits & flag != 0)
                .map(|(s, _)| [s.lon, s.lat])
                .collect();
            sidewinder_core::coverage::cells(&coords).1
        };
        let internal = rows_for(INTERNAL);
        let public = if is_public_feed.is_none() {
            Vec::new()
        } else if all_public {
            internal.clone()
        } else {
            rows_for(PUBLIC)
        };
        AudienceCoverage {
            public_routes,
            internal,
            public,
        }
    }

    /// The shape of a route between two of its stops, as [lng, lat] points;
    /// straight lines between the stops where it has none.
    pub fn shape_between(&self, route: u32, board: usize, alight: usize) -> Vec<[f64; 2]> {
        let r = &self.routes[route as usize];
        let stops = self.route_stops(route);
        if r.shape != NONE {
            let pts = &self.shape_pts[self.shape_at[r.shape as usize] as usize..self.shape_at[r.shape as usize + 1] as usize];
            let a = self.route_shape_at[r.stops_at as usize + board] as usize;
            let b = self.route_shape_at[r.stops_at as usize + alight] as usize;
            if a < b && b < pts.len() {
                let mut out: Vec<[f64; 2]> = Vec::with_capacity(b - a + 3);
                out.push(self.coord(stops[board]));
                out.extend(pts[a..=b].iter().map(|p| [f64::from(p[0]) * 1e-7, f64::from(p[1]) * 1e-7]));
                out.push(self.coord(stops[alight]));
                return out;
            }
        }
        stops[board..=alight].iter().map(|&s| self.coord(s)).collect()
    }
}

#[cfg(test)]
mod v4_tests {
    use super::*;
    use sidewinder_core::graph::Graph;

    #[test]
    fn timetable_rejects_mismatched_graph_id_and_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("sidewinder-tt-v4-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut g_a = Graph::empty();
        g_a.graph_id = [0xAA; 16];
        let mut g_b = Graph::empty();
        g_b.graph_id = [0xBB; 16];

        let tables = Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "map": crate::link::stamp(&g_a),
            }),
            stop_routes_at: vec![0],
            foot_out_at: vec![0],
            foot_in_at: vec![0],
            str_offsets: vec![0],
            shape_at: vec![0],
            ..Default::default()
        };

        let path = dir.join("map.swmap.transit");
        tables.write(&path).unwrap();
        assert_eq!(&std::fs::read(&path).unwrap()[..8], MAGIC);

        let mapped = MappedTimetable::load(&path).unwrap();
        assert!(mapped.check_graph(&g_a).is_ok());
        assert!(mapped.check_graph(&g_b).is_err(), "mismatched graph_id must be rejected");

        // Truncated, wrong-magic, and missing-graph_id files return Err without panicking.
        let bad = dir.join("bad.swmap.transit");
        for bytes in [b"".as_slice(), b"SWTRNS03", b"BYWAYT01xxxx", b"SWTRNS04\xff\xff\xff\xff\xff\xff\xff\xff"] {
            std::fs::write(&bad, bytes).unwrap();
            assert!(MappedTimetable::load(&bad).is_err());
            assert!(Timetable::load(&bad).is_err());
        }

        // Missing graph_id binary section must be rejected at load.
        let secs = sidewinder_core::sections::read(&path, MAGIC).unwrap();
        let without_id: Vec<(&str, &[u8])> = secs.iter().filter(|(k, _)| k.as_str() != "graph_id").map(|(k, v)| (k.as_str(), *v)).collect();
        let no_id_path = dir.join("no-id.swmap.transit");
        sidewinder_core::sections::write(&no_id_path, MAGIC, &without_id).unwrap();
        assert!(MappedTimetable::load(&no_id_path).is_err());
        assert!(Timetable::load(&no_id_path).is_err());

        // Check `check_graph` verifies stretches and LinkRec edge/seg bounds against real graph geometry.
        let mut g_with_edge = Graph {
            graph_id: [0xCC; 16],
            edge_geom: &[0, 2],
            geom: &[[0, 0], [10_000, 0]],
            node_coord: &[[0, 0], [10_000, 0]],
            ..Graph::empty()
        };
        g_with_edge.set_v4_edges(&[0], &[1], &[0], &[100.0], &[]);
        let mut linked_tables = Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "map": crate::link::stamp(&g_with_edge),
            }),
            stops: vec![StopRec::default()],
            stations: vec![StationRec::default()],
            station_stops: vec![0],
            stop_change: vec![0],
            stop_routes_at: vec![0, 0],
            foot_out_at: vec![0, 0],
            foot_in_at: vec![0, 0],
            link_foot: vec![LinkRec {
                edge: 0,
                seg: 0,
                t: 0.5,
                extra: 0,
                dist: 0,
            }],
            link_bike: vec![LinkRec::default()],
            str_offsets: vec![0],
            shape_at: vec![0],
            ..Default::default()
        };
        assert!(linked_tables.view().check().is_ok());
        assert!(linked_tables.view().check_graph(&g_with_edge).is_ok());

        // Out-of-bounds segment on valid edge must fail check_graph.
        linked_tables.link_foot[0].seg = 1;
        assert!(linked_tables.view().check_graph(&g_with_edge).is_err());
        linked_tables.link_foot[0].seg = 0;

        // Mismatched stretches count must fail check_graph.
        linked_tables.meta["map"]["stretches"] = serde_json::json!(99);
        assert!(linked_tables.view().check_graph(&g_with_edge).is_err());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn check_rejects_bad_stations_zero_stop_routes_overflows_and_bad_line_feeds() {
        let base = || Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "feeds": [{"id": "f0"}],
            }),
            stops: vec![StopRec::default(), StopRec::default()],
            stations: vec![
                StationRec {
                    stops_at: 0,
                    ..Default::default()
                },
                StationRec {
                    stops_at: 1,
                    ..Default::default()
                },
            ],
            station_stops: vec![0, 1],
            stop_change: vec![0; 2],
            lines: vec![LineRec { feed: 0, ..Default::default() }],
            routes: vec![RouteRec {
                stops_at: 0,
                n_stops: 2,
                trips_at: 0,
                n_trips: 1,
                line: 0,
                shape: NONE,
                days: 0,
            }],
            route_stop: vec![0, 1],
            route_flags: vec![BOARD | ALIGHT; 2],
            route_maxdep: vec![0, 60],
            route_minarr: vec![0, 60],
            route_shape_at: vec![0; 2],
            trips: vec![TripRec {
                next: NONE,
                ..Default::default()
            }],
            profiles: vec![0, 0, 60, 60],
            day_sets: vec![[1, 0]],
            stop_routes_at: vec![0, 1, 2],
            stop_routes: vec![[0, 0], [0, 1]],
            foot_out_at: vec![0; 3],
            foot_in_at: vec![0; 3],
            link_foot: vec![LinkRec::default(); 2],
            link_bike: vec![LinkRec::default(); 2],
            shape_at: vec![0],
            str_offsets: vec![0],
            gtfs_trip_id: vec![0],
            ..Default::default()
        };
        assert!(base().view().check().is_ok());

        // Non-monotone stations.stops_at
        let mut t = base();
        t.stations[0].stops_at = 2;
        t.stations[1].stops_at = 1;
        assert!(t.view().check().is_err());

        // stations.stops_at past station_stops.len()
        let mut t = base();
        t.stations[1].stops_at = 3;
        assert!(t.view().check().is_err());

        // station_stops entry >= stops.len()
        let mut t = base();
        t.station_stops[1] = 2;
        assert!(t.view().check().is_err());

        // Route with n_stops == 0
        let mut t = base();
        t.routes[0].n_stops = 0;
        assert!(t.view().check().is_err());

        // Route trips_at + n_trips wrapping u32
        let mut t = base();
        t.routes[0].trips_at = u32::MAX;
        t.routes[0].n_trips = 2;
        assert!(t.view().check().is_err());

        // Line feed >= feeds.len()
        let mut t = base();
        t.lines[0].feed = 1;
        assert!(t.view().check().is_err());
    }

    #[test]
    fn audience_coverage_matches_build_rules_and_excludes_held_only_cells() {
        // Stop 0 (public-only, in window), Stop 1 (shared public + held, in window),
        // Stop 2 (held-only, in window), Stop 3 (public, day 8 — outside 7-day window 1..8).
        let t = Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "feeds": [
                    {"id": "open", "validTo": "2026-12-20"},
                    {"id": "held", "validTo": "2026-11-10"},
                ],
            }),
            stops: vec![
                StopRec {
                    lon: 0,
                    lat: 0,
                    feed: 0,
                    ..Default::default()
                },
                StopRec {
                    lon: 1_000_000,
                    lat: 0,
                    feed: 0,
                    ..Default::default()
                },
                StopRec {
                    lon: 3_000_000,
                    lat: 0,
                    feed: 1,
                    ..Default::default()
                },
                StopRec {
                    lon: 5_000_000,
                    lat: 0,
                    feed: 0,
                    ..Default::default()
                },
            ],
            lines: vec![LineRec { feed: 0, ..Default::default() }, LineRec { feed: 1, ..Default::default() }],
            routes: vec![
                // Route 0: public, runs on day 1 (first day of 7-day window 1..8), serves stops 0 and 1.
                RouteRec {
                    stops_at: 0,
                    n_stops: 2,
                    line: 0,
                    days: 0,
                    shape: NONE,
                    ..Default::default()
                },
                // Route 1: held, runs on day 7 (last day of 7-day window 1..8), serves stops 1 and 2.
                RouteRec {
                    stops_at: 2,
                    n_stops: 2,
                    line: 1,
                    days: 1,
                    shape: NONE,
                    ..Default::default()
                },
                // Route 2: public, runs on day 8 (just outside 7-day window 1..8), serves stop 3.
                RouteRec {
                    stops_at: 4,
                    n_stops: 1,
                    line: 0,
                    days: 2,
                    shape: NONE,
                    ..Default::default()
                },
            ],
            route_stop: vec![0, 1, 1, 2, 3],
            day_sets: vec![[1 << 1, 0], [1 << 7, 0], [1 << 8, 0]],
            ..Default::default()
        };
        let tt = t.view();
        let build_rows = tt.coverage_rows(COVERAGE_FROM_DAY);
        let audience = tt.coverage_by_audience(COVERAGE_FROM_DAY, |feed| feed == 0);
        assert_eq!(audience.public_routes, [true, false, true]);
        assert_eq!(audience.internal, build_rows);
        assert_eq!(audience.internal, [[0, 0, 1], [0, 3, 3]]);
        assert_eq!(audience.public, [[0, 0, 1]]);

        // All feeds held -> public coverage is empty, internal still has all cells.
        let none_public = tt.coverage_by_audience(COVERAGE_FROM_DAY, |_| false);
        assert_eq!(none_public.internal, build_rows);
        assert!(none_public.public.is_empty());

        // All feeds public -> public equals internal.
        let all_public = tt.coverage_by_audience(COVERAGE_FROM_DAY, |_| true);
        assert_eq!(all_public.internal, build_rows);
        assert_eq!(all_public.public, build_rows);

        // valid_until selects earliest validTo among visible feeds.
        let feeds = t.meta["feeds"].as_array().unwrap();
        assert_eq!(valid_until(feeds.iter()), Some("2026-11-10".to_string()));
        assert_eq!(valid_until(feeds.iter().filter(|f| f["id"] == "open")), Some("2026-12-20".to_string()));
        assert_eq!(valid_until(std::iter::empty()), None);
    }

    #[test]
    fn earliest_crosses_utc_midnight_to_next_day() {
        // Two stops on one route. Trip 0 starts at 00:28 UTC on day 2 (e.g. 18:28 UTC-6),
        // and Trip 1 starts at 23:28 UTC on day 1 (e.g. 17:28 UTC-6) with a 90-minute offset
        // to stop 1 (departing stop 1 at 00:58 UTC on day 2).
        let t = Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "feeds": [{"id": "commuter"}],
            }),
            stops: vec![StopRec::default(), StopRec::default()],
            lines: vec![LineRec::default()],
            routes: vec![RouteRec {
                stops_at: 0,
                n_stops: 2,
                trips_at: 0,
                n_trips: 2,
                line: 0,
                days: 0,
                shape: NONE,
            }],
            route_stop: vec![0, 1],
            route_flags: vec![BOARD, ALIGHT],
            route_maxdep: vec![0, 5400],
            route_minarr: vec![0, 120],
            trips: vec![
                // Trip 0: 00:28 UTC (1680s), reaches stop 1 in 2 min (00:30 UTC). Runs on day 2.
                TripRec {
                    first_dep: 1680,
                    profile: 0,
                    days: 1,
                    next: NONE,
                    ..Default::default()
                },
                // Trip 1: 23:28 UTC (84480s), reaches stop 1 in 90 min (24:58 = 00:58 UTC day 2). Runs on day 1.
                TripRec {
                    first_dep: 84_480,
                    profile: 4,
                    days: 2,
                    next: NONE,
                    ..Default::default()
                },
            ],
            profiles: vec![0, 0, 120, 120, 0, 0, 5400, 5400],
            day_sets: vec![
                [(1 << 1) | (1 << 2), 0], // route union
                [1 << 2, 0],              // trip 0: day 2 only
                [1 << 1, 0],              // trip 1: day 1 only
            ],
            ..Default::default()
        };
        let tt = t.view();

        // At 23:25 UTC on day 1, stop 0 catches Trip 1 on day 1 (23:28 UTC).
        let before = tt.earliest(0, 0, 86_400 + 23 * 3600 + 25 * 60, |_, _, _| true);
        assert_eq!(before, Some((1, 1, 86_400 + 84_480)));

        // At 23:30 UTC on day 1 (just after Trip 1), stop 0 must cross UTC midnight
        // and find Trip 0 at 00:28 UTC on day 2.
        let across = tt.earliest(0, 0, 86_400 + 23 * 3600 + 30 * 60, |_, _, _| true);
        assert_eq!(across, Some((0, 2, 2 * 86_400 + 1680)));

        // At 23:55 UTC on day 1 at stop 1: Trip 1 from day 1 departs stop 1 at 00:58 UTC on day 2,
        // but Trip 0 starting on day 2 departs stop 1 earlier at 00:30 UTC and must win.
        let beat = tt.earliest(0, 1, 86_400 + 23 * 3600 + 55 * 60, |_, _, _| true);
        assert_eq!(beat, Some((0, 2, 2 * 86_400 + 1800)));

        // Past the last day with service (day 3) returns None cleanly.
        assert_eq!(tt.earliest(0, 0, 3 * 86_400, |_, _, _| true), None);
    }

    #[test]
    fn route_n_stops_above_u16_max_is_rejected_on_load() {
        let dir = std::env::temp_dir().join(format!("sidewinder-tt-nstops-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let too_many = usize::from(u16::MAX) + 1;
        let mut tables = Tables {
            meta: serde_json::json!({
                "format": FORMAT,
                "t0": 1_700_000_000i64,
                "timeZones": ["UTC"],
                "feeds": [{"id": "f0"}],
            }),
            stops: vec![StopRec::default()],
            stations: vec![StationRec {
                stops_at: 0,
                ..Default::default()
            }],
            station_stops: vec![0],
            stop_change: vec![0],
            lines: vec![LineRec { feed: 0, ..Default::default() }],
            routes: vec![RouteRec {
                stops_at: 0,
                n_stops: u32::from(u16::MAX),
                trips_at: 0,
                n_trips: 1,
                line: 0,
                shape: NONE,
                days: 0,
            }],
            route_stop: vec![0; too_many],
            route_flags: vec![BOARD | ALIGHT; too_many],
            route_maxdep: vec![0; too_many],
            route_minarr: vec![0; too_many],
            route_shape_at: vec![0; too_many],
            trips: vec![TripRec {
                next: NONE,
                ..Default::default()
            }],
            profiles: vec![0; too_many * 2],
            day_sets: vec![[1, 0]],
            stop_routes_at: vec![0, 0],
            foot_out_at: vec![0, 0],
            foot_in_at: vec![0, 0],
            link_foot: vec![LinkRec::default()],
            link_bike: vec![LinkRec::default()],
            shape_at: vec![0],
            str_offsets: vec![0],
            gtfs_trip_id: vec![0],
            ..Default::default()
        };

        let ok_path = dir.join("ok.swmap.transit");
        tables.write(&ok_path).unwrap();
        assert!(tables.view().check().is_ok());
        assert!(MappedTimetable::load(&ok_path).is_ok());

        tables.routes[0].n_stops = u32::from(u16::MAX) + 1;
        let bad_path = dir.join("too-many-stops.swmap.transit");
        tables.write(&bad_path).unwrap();
        assert!(tables.view().check().is_err());
        assert!(MappedTimetable::load(&bad_path).is_err());
        let Err(err) = Timetable::load(&bad_path) else {
            panic!("expected route with n_stops > u16::MAX to be rejected");
        };
        assert!(err.to_string().contains("65535"), "{err:#}");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
