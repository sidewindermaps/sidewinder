//! Reading an OpenStreetMap extract (.osm.pbf): the ways a bike or a walker
//! can use, the route relations they're on, and the nodes they need.
//!
//! Two passes over the file through the shared reader (`sidewinder_osm`),
//! each spread across every core: ways and relations first, then the nodes
//! those ways reference, each unpacking only the blocks holding its kinds.
//! A tag that isn't UTF-8 is an error; a role that isn't is treated as empty.
//! Memory is what limits how big a region can be built, so a way is worked out
//! as it's read (`tags::way_info`) and only that is kept, on disk until the
//! graph is written, with its nodes in one flat list: never its tags, and
//! nothing on the heap per way.

use crate::mapped_arrays::Big;
use crate::tags::{self, Tags};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use sidewinder_core::car::{CarExit, CarSign, CarWay};
use sidewinder_core::graph::iso8601;
use sidewinder_core::graph::{NONE, WayInfo};
pub use sidewinder_core::kinds::{
    N_BARRIER, N_BLOCKS_BIKE, N_BLOCKS_FOOT, N_CROSSING, N_CROSSING_MARKED, N_CROSSING_UNMARKED, N_GIVE_WAY, N_SIGNALS, N_STOP, N_STOP_ALL,
};
use sidewinder_core::rider_ends::RiderWay;
use sidewinder_osm::pbf::{Block, Pbf, Ty};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// highway=* values retained for riders or as car-only junction arms.
/// Traveller and car access decide which of these ways stay in the graph.
pub const ROUTABLE: &[&str] = &[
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
    "unclassified",
    "residential",
    "living_street",
    "service",
    "road",
    "track",
    "path",
    "footway",
    "cycleway",
    "bridleway",
    "steps",
    "pedestrian",
    "platform",
    "corridor",
    "busway",
];

fn keep_key(k: &str) -> bool {
    matches!(
        k,
        "highway"
            | "route"
            | "ferry"
            | "shuttle_train"
            | "duration"
            | "name"
            | "ref"
            | "oneway"
            | "junction"
            | "access"
            | "bicycle"
            | "foot"
            | "vehicle"
            | "motor_vehicle"
            | "motorcar"
            | "bus"
            | "psv"
            | "taxi"
            | "busway"
            | "toll"
            | "destination"
            | "destination:ref"
            | "junction:ref"
            | "impassable"
            | "status"
            | "surface"
            | "smoothness"
            | "tracktype"
            | "maxspeed"
            | "source:maxspeed"
            | "zone:maxspeed"
            | "lanes"
            | "segregated"
            | "bicycle_road"
            | "cyclestreet"
            | "sidewalk"
            | "footway"
            | "path"
            | "crossing"
            | "bridge"
            | "bridge:name"
            | "tunnel"
            | "covered"
            | "location"
            | "layer"
            | "lit"
            | "width"
            | "maxwidth"
            | "maxwidth:physical"
            | "est_width"
            | "incline"
            | "service"
            | "area"
            | "sac_scale"
            | "railway"
            | "motorroad"
            | "designation"
            | "mtb:scale"
            | "class:bicycle"
            | "class:bicycle:touring"
    ) || [
        "cycleway",
        "busway:",
        "oneway:",
        "maxspeed:",
        "lanes:",
        "bicycle:",
        "vehicle:",
        "motorcar:",
        "motor_vehicle:",
        "sidewalk:",
        "crossing:",
        "access:",
        "foot:",
    ]
    .iter()
    .any(|p| k.starts_with(p))
}

/// A routable way with its own copy of the tags routing reads, as `read`
/// gives it for looking at a way. The build never keeps tags.
pub struct RawWay {
    pub id: i64,
    pub nodes: Vec<i64>,
    pub tags: Vec<(String, String)>,
}

impl Tags for RawWay {
    fn tag(&self, k: &str) -> Option<&str> {
        self.tags.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str())
    }
    fn each(&self, f: &mut dyn FnMut(&str, &str)) {
        for (k, v) in &self.tags {
            f(k, v);
        }
    }
}

/// A turn restriction (type=restriction), kept for routing with turn costs.
#[derive(Clone)]
pub struct Restriction {
    pub car_kind: String,
    pub car_conditional: bool,
    pub kind: String,
    pub from: i64,
    pub via: i64,
    pub via_ways: Vec<i64>,
    pub ambiguous_members: bool,
    pub conditional: bool,
    pub to: i64,
    pub except: String,
}

/// Classify OSM pedestrian/cycle crossing tags (`highway=crossing`, `crossing=*`,
/// `crossing:signals=*`, `crossing:markings=*`, `footway=crossing`, `cycleway=crossing`)
/// into `N_CROSSING`, `N_CROSSING_MARKED`, `N_CROSSING_UNMARKED`, and `N_SIGNALS`.
///
/// Per OSM tagging conventions:
/// - Explicit signal/marking values (`crossing=traffic_signals|marked|zebra|uncontrolled|
///   pelican|toucan|pegasus|puffin`, `crossing:signals=yes`, or `crossing:markings` != `no`)
///   indicate a marked or signalized crossing.
/// - A bare `highway=crossing` (or `footway|cycleway=crossing` on a primary feature node)
///   with no `crossing=*` value, or `crossing=unmarked|no`, defaults to an unmarked crossing
///   unless it is a rail level crossing (`railway=crossing|level_crossing`) or carries
///   positive signals/markings.
fn crossing_flags(has_feature: bool, highway_crossing: bool, way_crossing: bool, crossing: &str, signals: &str, markings: &str, railway: &str) -> u16 {
    let mut f = 0u16;
    if highway_crossing {
        f |= N_CROSSING;
    }
    if !crossing.is_empty() {
        f |= N_CROSSING;
        match crossing {
            "traffic_signals" => f |= N_SIGNALS | N_CROSSING_MARKED,
            "marked" | "zebra" | "uncontrolled" | "pelican" | "toucan" | "pegasus" | "puffin" => f |= N_CROSSING_MARKED,
            _ => {}
        }
    }
    if signals == "yes" {
        f |= N_SIGNALS;
    }
    if !markings.is_empty() && markings != "no" {
        f |= N_CROSSING_MARKED;
    }
    let is_rail = matches!(railway, "crossing" | "level_crossing");
    let has_signals_or_markings = signals == "yes" || (!markings.is_empty() && markings != "no");
    let bare_unmarked = crossing.is_empty() && (signals == "no" || markings == "no" || (f & N_CROSSING != 0) || way_crossing);
    if has_feature && !is_rail && !has_signals_or_markings && (bare_unmarked || matches!(crossing, "unmarked" | "no")) {
        f |= N_CROSSING | N_CROSSING_UNMARKED;
    }
    f
}

/// Check whether a barrier blocks a travel mode (`bicycle` or `foot`), and whether
/// the restriction is solely due to `access=private` / `<mode>=private`.
fn barrier_mode_blocked(barrier: &str, access: &str, mode_tag: &str, physical_blocks: &[&str], allow: &[&str]) -> (bool, bool) {
    if allow.contains(&mode_tag) {
        return (false, false);
    }
    let is_blocked = |a: &str, m: &str| matches!(m, "no" | "private") || physical_blocks.contains(&barrier) || matches!(a, "no" | "private");
    if !is_blocked(access, mode_tag) {
        return (false, false);
    }
    let lift_private = |v| if v == "private" { "" } else { v };
    let private_only = !is_blocked(lift_private(access), lift_private(mode_tag));
    (true, private_only)
}

/// Classify OSM `barrier=*` node passability for bicycles and pedestrians per OSM
/// barrier and access defaults (`fence`, `wall`, `kissing_gate`, `stile`, `turnstile`
/// block bicycles unless `bicycle=yes|designated|permissive|dismount`; `fence` and `wall`
/// block pedestrians unless `foot=yes|designated|permissive`; `access`/`bicycle`/`foot`
/// values of `no` or `private` also block unless overridden).
fn barrier_flags(barrier: &str, access: &str, bicycle: &str, foot: &str) -> u16 {
    if barrier.is_empty() {
        return 0;
    }
    let mut f = N_BARRIER;
    let (bike_blocked, bike_private) = barrier_mode_blocked(
        barrier,
        access,
        bicycle,
        &["fence", "wall", "kissing_gate", "stile", "turnstile"],
        &["yes", "designated", "permissive", "dismount"],
    );
    if bike_blocked {
        f |= N_BLOCKS_BIKE;
        if bike_private {
            f |= sidewinder_core::kinds::N_PRIVATE_BIKE;
        }
    }
    let (foot_blocked, foot_private) = barrier_mode_blocked(barrier, access, foot, &["fence", "wall"], &["yes", "designated", "permissive"]);
    if foot_blocked {
        f |= N_BLOCKS_FOOT;
        if foot_private {
            f |= sidewinder_core::kinds::N_PRIVATE_FOOT;
        }
    }
    f
}

fn node_flags<'a>(tags: impl Iterator<Item = (&'a str, &'a str)>) -> u16 {
    let mut f = 0u16;
    let mut ramp_meter = false;
    let (mut motorcar, mut motor, mut vehicle, mut kerb, mut bollard) = (None, None, None, "", "");
    let mut car_access = None;
    let (mut barrier, mut access, mut bicycle, mut foot) = ("", "", "", "");
    let (mut crossing, mut signals, mut markings, mut railway, mut highway_crossing, mut way_crossing, mut has_feature) = ("", "", "", "", false, false, false);
    for (k, v) in tags {
        match k {
            "highway" if v == "traffic_signals" => f |= N_SIGNALS,
            "highway" if v == "crossing" => highway_crossing = true,
            "highway" if v == "stop" => f |= N_STOP,
            // An all-way stop; it comes with highway=stop, which makes the node a junction.
            "stop" if v == "all" => f |= N_STOP_ALL,
            "highway" if v == "give_way" => f |= N_GIVE_WAY,
            "crossing" => crossing = v,
            "crossing:signals" => signals = v,
            "crossing:markings" => markings = v,
            "railway" => railway = v,
            "footway" | "cycleway" if v == "crossing" => way_crossing = true,
            "motorcar" => motorcar = Some(v),
            "motor_vehicle" => motor = Some(v),
            "vehicle" => vehicle = Some(v),
            "kerb" => kerb = v,
            "bollard" => bollard = v,
            "barrier" => barrier = v,
            "access" => {
                access = v;
                car_access = Some(v);
            }
            "bicycle" => bicycle = v,
            "foot" => foot = v,
            "traffic_signals" => ramp_meter = v == "ramp_meter",
            _ => {}
        }
        // Only treat nodes with a primary OSM feature tag as crossings/junctions.
        has_feature |= matches!(k, "barrier" | "highway" | "railway" | "crossing" | "ford");
    }
    f |= crossing_flags(has_feature, highway_crossing, way_crossing, crossing, signals, markings, railway);
    f |= barrier_flags(barrier, access, bicycle, foot);
    if crate::car::blocks_car(barrier, motorcar.or(motor).or(vehicle).or(car_access), kerb, bollard) {
        f |= sidewinder_core::kinds::N_BLOCKS_CAR;
    }
    if ramp_meter {
        f &= !N_SIGNALS;
    }
    f
}

/// Map OSM cycle/walking route `network=*` tags to a four-tier hierarchy:
/// international (4) > national (3) > regional (2) > local or unspecified (1).
fn network_level(v: &str, bike: bool) -> u8 {
    let (intl, natl, reg) = if bike { ("icn", "ncn", "rcn") } else { ("iwn", "nwn", "rwn") };
    if v.eq_ignore_ascii_case(intl) {
        4
    } else if v.eq_ignore_ascii_case(natl) {
        3
    } else if v.eq_ignore_ascii_case(reg) {
        2
    } else {
        1 // lcn/lwn, or any other network treated as local
    }
}

/// Each routable way in a block (highway=* in ROUTABLE, or a ferry; two nodes or more):
/// its id, the tags routing reads, and its nodes, a node twice in a row (a
/// mapping slip) once.
fn routable_ways<'a>(block: &Block<'a>, mut f: impl FnMut(i64, &[(&'a str, &'a str)], &[i64])) -> Result<()> {
    let mut tags = Vec::new();
    let mut nodes = Vec::new();
    block.ways(|w| {
        tags.clear();
        let mut highway = None;
        for t in block.tags(w.tags) {
            let (k, v) = t.with_context(|| format!("way {}", w.id))?;
            if k == "highway" {
                highway = Some(v);
            }
            if keep_key(k) {
                tags.push((k, v));
            }
        }
        let routable = match highway {
            Some(hw) => ROUTABLE.contains(&hw),
            None => crate::tags::is_ferry(tags.as_slice()),
        };
        if !routable {
            return Ok(());
        }
        nodes.clear();
        let mut refs = w.refs;
        let mut id = 0i64;
        while let Some(d) = refs.next_sint()? {
            id = id.checked_add(d).context("way node ref overflows i64")?;
            nodes.push(id);
        }
        nodes.dedup();
        if nodes.len() >= 2 {
            f(w.id, &tags, &nodes);
        }
        Ok(())
    })
}

/// What routing reads from relations: the ways on bike and walking routes,
/// each with its network's level, and turn restrictions.
#[derive(Default)]
struct Relations {
    bike: Vec<(i64, u8)>,
    foot: Vec<(i64, u8)>,
    restrictions: Vec<Restriction>,
}

impl Relations {
    fn read(&mut self, block: &Block) -> Result<()> {
        block.relations(|r| {
            let mut kind = "";
            let mut route = "";
            let mut network = "";
            let mut restriction = "";
            let (mut car_kind, mut car_rank, mut car_conditional) = ("", 0, false);
            let mut except = "";
            let mut conditional = false;
            for t in block.tags(r.tags) {
                let (k, v) = t.with_context(|| format!("relation {}", r.id))?;
                let rank = match k {
                    "restriction" => 1,
                    "restriction:vehicle" => 2,
                    "restriction:motor_vehicle" => 3,
                    "restriction:motorcar" => 4,
                    _ => 0,
                };
                if rank > car_rank {
                    car_kind = v;
                    car_rank = rank;
                }
                car_conditional |= matches!(
                    k,
                    "restriction:conditional"
                        | "restriction:vehicle:conditional"
                        | "restriction:motorcar:conditional"
                        | "restriction:motor_vehicle:conditional"
                );
                match k {
                    "type" => kind = v,
                    "route" => route = v,
                    "network" => network = v,
                    "restriction" | "restriction:bicycle" if restriction.is_empty() || k == "restriction:bicycle" => restriction = v,
                    "except" => except = v,
                    "restriction:conditional" | "restriction:bicycle:conditional" => conditional = true,
                    _ => {}
                }
            }
            if kind == "route" && (route == "bicycle" || matches!(route, "foot" | "hiking" | "walking")) {
                let bike = route == "bicycle";
                let level = network_level(network, bike);
                for m in r.members() {
                    let m = m?;
                    if m.kind == Ty::Way {
                        if bike {
                            self.bike.push((m.id, level));
                        } else {
                            self.foot.push((m.id, level));
                        }
                    }
                }
            } else if kind == "restriction" {
                let (mut from, mut via, mut to) = (0i64, 0i64, 0i64);
                let mut via_ways = Vec::new();
                let mut ambiguous_members = false;
                for m in r.members() {
                    let m = m?;
                    // A role that isn't a string counts as none, as osmpbf read it.
                    let role = block.strings.try_get(m.role).unwrap_or("");
                    match (role, m.kind) {
                        ("from", Ty::Way) if from == 0 => from = m.id,
                        ("to", Ty::Way) if to == 0 => to = m.id,
                        ("via", Ty::Node) if via == 0 => via = m.id,
                        ("via", Ty::Way) => via_ways.push(m.id),
                        ("from" | "to" | "via", _) => ambiguous_members = true,
                        _ => {}
                    }
                }
                if !via_ways.is_empty() || ((!restriction.is_empty() || !car_kind.is_empty() || car_conditional) && from != 0 && via != 0 && to != 0) {
                    ambiguous_members |= from == 0 || to == 0 || (via != 0 && !via_ways.is_empty());
                    self.restrictions.push(Restriction {
                        kind: restriction.to_string(),
                        car_conditional: car_conditional && car_kind.is_empty(),
                        car_kind: car_kind.to_string(),
                        from,
                        via,
                        via_ways,
                        ambiguous_members,
                        conditional,
                        to,
                        except: except.to_string(),
                    });
                }
            }
            Ok(())
        })
    }

    fn append(&mut self, mut other: Relations) {
        self.bike.append(&mut other.bike);
        self.foot.append(&mut other.foot);
        self.restrictions.append(&mut other.restrictions);
    }
}

/// Way id → the most important network it's on (4 international .. 1
/// local), from every (way, level) a route lists; sorted by way id.
fn networks(mut on: Vec<(i64, u8)>) -> Vec<(i64, u8)> {
    on.par_sort_unstable();
    let mut out: Vec<(i64, u8)> = Vec::with_capacity(on.len());
    for (id, level) in on {
        match out.last_mut() {
            Some(last) if last.0 == id => last.1 = last.1.max(level),
            _ => out.push((id, level)),
        }
    }
    out
}

const SHARDS: usize = 64;

/// Names, refs and surfaces, numbered as ways are read on every core, each
/// string held once. Which thread meets a string first is chance, so they're
/// renumbered afterwards in the order the ways come (each way's name, ref,
/// then surface), the order the graph has always had them in.
struct Interner {
    shards: Vec<Mutex<HashMap<Box<str>, u32>>>,
}

impl Interner {
    fn new() -> Interner {
        Interner {
            shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
        }
    }

    /// A provisional id: 0 for "", otherwise one more than the string's shard
    /// and its place there.
    fn id(&self, s: &str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        let shard = (BuildHasherDefault::<DefaultHasher>::default().hash_one(s) % SHARDS as u64) as usize;
        let mut m = self.shards[shard].lock().expect("string interner shard mutex poisoned");
        let local = match m.get(s) {
            Some(&l) => l,
            None => {
                let l = m.len() as u32;
                m.insert(s.into(), l);
                l
            }
        };
        1 + local * SHARDS as u32 + shard as u32
    }

    fn renumber(self) -> Renumber {
        let text: Vec<Vec<Box<str>>> = self
            .shards
            .into_iter()
            .map(|m| {
                let m = m.into_inner().expect("string interner shard mutex poisoned");
                let mut v = vec![Box::<str>::default(); m.len()];
                for (s, l) in m {
                    v[l as usize] = s;
                }
                v
            })
            .collect();
        Renumber {
            id: text.iter().map(|t| vec![NONE; t.len()]).collect(),
            text,
            offsets: vec![0, 0],
            bytes: Vec::new(),
        }
    }
}

/// Gives strings their final ids as the ways come, and lays them out as the
/// graph keeps them: offsets and bytes, with 0 the empty string.
struct Renumber {
    text: Vec<Vec<Box<str>>>,
    id: Vec<Vec<u32>>,
    offsets: Vec<u32>,
    bytes: Vec<u8>,
}

impl Renumber {
    fn way(&mut self, w: &mut WayInfo) {
        for s in [&mut w.name, &mut w.ref_, &mut w.surface] {
            self.string(s);
        }
    }

    fn string(&mut self, s: &mut u32) {
        if *s == 0 {
            return;
        }
        let (shard, local) = ((*s - 1) as usize % SHARDS, (*s - 1) as usize / SHARDS);
        let to = &mut self.id[shard][local];
        if *to == NONE {
            *to = (self.offsets.len() - 1) as u32;
            self.bytes.extend_from_slice(self.text[shard][local].as_bytes());
            self.offsets.push(self.bytes.len() as u32);
        }
        *s = *to;
    }

    fn finish(self) -> (Vec<u32>, Vec<u8>) {
        (self.offsets, self.bytes)
    }
}

/// Looks node ids up in the sorted list of those wanted. A block lists its
/// nodes by id, so each search starts where the last one ended and gallops
/// forward, a few steps instead of a binary search over every node.
#[derive(Default)]
struct Cursor {
    at: usize,
    last: i64,
}

impl Cursor {
    fn find(&mut self, ids: &[i64], id: i64) -> Option<u32> {
        if id < self.last {
            self.at = 0; // out of order: search them all
        }
        self.last = id;
        let lo = self.at;
        let mut step = 1;
        while lo + step <= ids.len() && ids[lo + step - 1] < id {
            step *= 2;
        }
        let from = lo + step / 2;
        let to = (lo + step).min(ids.len());
        let p = from + ids[from..to].partition_point(|&x| x < id);
        self.at = p;
        (p < ids.len() && ids[p] == id).then_some(p as u32)
    }
}

/// The ways, kept in a scratch file until they're written into the graph:
/// they're a sixth of it, so readers take one batch at a time.
pub struct Ways {
    file: File,
    len: usize,
}

/// Ways read or written at a time.
const WAYS_AT_ONCE: usize = 1 << 14;

impl Ways {
    #[cfg(test)]
    pub(crate) fn for_test(ways: &[WayInfo]) -> Self {
        let mut out = Self::create(&std::env::temp_dir()).unwrap();
        out.append(ways).unwrap();
        out
    }

    fn create(dir: &Path) -> Result<Ways> {
        static N: AtomicUsize = AtomicUsize::new(0);
        let path = dir.join(format!(".sidewinder-ways-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        // Nothing else needs to see it: gone from the directory now, and
        // from the disk once it's closed.
        std::fs::remove_file(&path)?;
        Ok(Ways { file, len: 0 })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn append(&mut self, ways: &[WayInfo]) -> Result<()> {
        self.file.write_all_at(bytemuck::cast_slice(ways), (self.len * size_of::<WayInfo>()) as u64)?;
        self.len += ways.len();
        Ok(())
    }

    /// Each run of ways in order, with the index of its first.
    pub fn each(&self, mut f: impl FnMut(usize, &[WayInfo]) -> Result<()>) -> Result<()> {
        let mut buf = vec![WayInfo::default(); WAYS_AT_ONCE.min(self.len)];
        let mut at = 0;
        while at < self.len {
            let k = WAYS_AT_ONCE.min(self.len - at);
            self.file
                .read_exact_at(bytemuck::cast_slice_mut(&mut buf[..k]), (at * size_of::<WayInfo>()) as u64)?;
            f(at, &buf[..k])?;
            at += k;
        }
        Ok(())
    }

    /// Way `i`.
    fn get(&self, i: usize) -> Result<WayInfo> {
        let mut w = WayInfo::default();
        self.file.read_exact_at(bytemuck::bytes_of_mut(&mut w), (i * size_of::<WayInfo>()) as u64)?;
        Ok(w)
    }

    /// Replaces the ways from `i` on. Threads may each write their own ways at once.
    fn put(&self, i: usize, ways: &[WayInfo]) -> Result<()> {
        self.file.write_all_at(bytemuck::cast_slice(ways), (i * size_of::<WayInfo>()) as u64)?;
        Ok(())
    }

    /// Read in the graph's spatial order, keeping only one output batch on
    /// the heap. The scratch mapping goes away when writing finishes.
    pub fn in_order(&self, order: &[u32], mut f: impl FnMut(usize, &[WayInfo]) -> Result<()>) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        // The order jumps all over the file (2.6 GB in the US), and by now the
        // elevation tiles have pushed it out of the page cache: on spinning
        // disks, reading it that way is a seek a page. So read it through in
        // one pass first (MAP_POPULATE, Linux; elsewhere the disk is an SSD).
        // SAFETY: the scratch file is owned here. Its only other writer, pass
        // 3's `put`, finishes inside `Extract::read_on`, before the build reads
        // ways in order. No slice escapes this method.
        let map = unsafe { memmap2::MmapOptions::new().populate().map(&self.file)? };
        let ways: &[WayInfo] = bytemuck::try_cast_slice(&map).map_err(|e| anyhow::anyhow!("ways scratch file misaligned or truncated: {e:?}"))?;
        if ways.len() != self.len {
            bail!("ways scratch file has {} ways, expected {}", ways.len(), self.len);
        }
        let mut buf = Vec::with_capacity(WAYS_AT_ONCE.min(self.len));
        for (run, indices) in order.chunks(WAYS_AT_ONCE).enumerate() {
            buf.clear();
            for &i in indices {
                let w = ways
                    .get(i as usize)
                    .copied()
                    .with_context(|| format!("way index {i} out of range (len {})", ways.len()))?;
                buf.push(w);
            }
            f(run * WAYS_AT_ONCE, &buf)?;
        }
        Ok(())
    }

    /// Each run of ways in order, with the index of its first, to change.
    fn update(&mut self, mut f: impl FnMut(usize, &mut [WayInfo])) -> Result<()> {
        let mut buf = vec![WayInfo::default(); WAYS_AT_ONCE.min(self.len)];
        let mut at = 0;
        while at < self.len {
            let k = WAYS_AT_ONCE.min(self.len - at);
            let pos = (at * size_of::<WayInfo>()) as u64;
            self.file.read_exact_at(bytemuck::cast_slice_mut(&mut buf[..k]), pos)?;
            f(at, &mut buf[..k]);
            self.file.write_all_at(bytemuck::cast_slice(&buf[..k]), pos)?;
            at += k;
        }
        Ok(())
    }
}

/// What the build takes from an extract.
pub struct Extract {
    /// When the extract's data is from (its replication timestamp, ISO 8601), if it says.
    pub as_of: Option<String>,
    /// Routable ways read, whether a bike or a walker may use them or not.
    pub ways_read: usize,
    /// Which countries the ways are in, and what reading some of them again
    /// under their country's rules took.
    pub countries: CountryStats,
    /// The ways a bike or a walker may use, by OSM id: what each is, and the
    /// route networks it's on. Names, refs and surfaces are ids into `str_*`.
    pub ways: Ways,
    pub restrictions: Vec<Restriction>,
    /// Dense sidewalk facts in the current way order, including unknowns.
    pub(crate) way_sides: Vec<u8>,
    /// Sparse extended 32-bit way flags (`(way_index, flags)`) for ways with nonzero bits.
    pub(crate) way_flags: Vec<(u32, u32)>,
    pub(crate) car_ways: Vec<CarWay>,
    pub(crate) car_signs: Vec<CarSign>,
    pub(crate) car_exits: Vec<CarExit>,
    /// Private streets' rider facts, sorted by way index.
    pub(crate) rider_ways: Vec<RiderWay>,
    pub(crate) facility_facts: Vec<sidewinder_core::graph::FacilityFacts>,
    pub(crate) riding_speeds: Vec<sidewinder_core::graph::RidingSpeed>,
    /// Way `i`'s nodes are `way_nodes[way_start[i]..way_start[i + 1]]`,
    /// indices into the node lists; NONE where the extract doesn't have the
    /// node (the way crosses its edge), which breaks the way in two.
    pub(crate) way_start: Big<u32>,
    pub(crate) way_nodes: Big<u32>,
    /// Every node those ways use, by OSM id.
    pub(crate) node_ids: Big<i64>,
    /// Their positions (i32::MIN when the extract doesn't have the node)
    /// and flags.
    pub(crate) node_coord: Big<[i32; 2]>,
    pub(crate) node_flags: Big<u16>,
    /// The strings `ways` refers to, as the graph keeps them: string `i` is
    /// `str_bytes[str_offsets[i]..str_offsets[i + 1]]`, and 0 is "".
    pub(crate) str_offsets: Vec<u32>,
    pub(crate) str_bytes: Vec<u8>,
}

/// The countries an extract's ways are in (countries.rs).
#[derive(Default, Debug)]
pub struct CountryStats {
    /// Ways kept, by country ("" at sea or in a gap in the borders), most first.
    pub ways: Vec<(String, usize)>,
    /// Ways read again in pass 3, because their country's rules aren't the
    /// default, and the blobs they were read from.
    pub reread: usize,
    pub blobs: usize,
    /// Seconds for the lookups and pass 3.
    pub secs: f64,
}

/// One blob's share of the first pass.
#[derive(Default)]
struct Pass1 {
    bridges: crate::bridges::Collector,
    /// The block's place in the file.
    seq: usize,
    has_nodes: bool,
    routable: usize,
    /// The lowest and highest id of the ways it kept, for pass 3.
    ids: Option<(i64, i64)>,
    ways: Vec<WayInfo>,
    /// Bike speeds (forward, backward) for a way when it belongs to a cycle
    /// route network, stored only where they differ from its non-network speeds:
    /// `(way, speeds)`.
    on_network: Vec<(u32, (f32, f32))>,
    riding: Vec<(u32, [(f32, f32); 2])>,
    facilities: Vec<tags::BuildFacility>,
    way_sides: Vec<u8>,
    way_flags: Vec<(u32, u32)>,
    car_ways: Vec<CarWay>,
    car_signs: Vec<CarSign>,
    /// Private streets' rider facts, by the blob's way index.
    rider: Vec<RiderWay>,
    lens: Vec<u32>,
    nodes: Vec<i64>,
    rels: Relations,
}

/// What the build keeps of a way's tags: what the way is, its bike speeds on
/// a bike network where they differ, and its riding speeds where scofflaw
/// liberties open it and change them.
struct Facts {
    info: WayInfo,
    on_network: Option<(f32, f32)>,
    riding: Option<[(f32, f32); 2]>,
    facilities: [Option<tags::BuildFacility>; 2],
    way_sides: u8,
    way_flags: u32,
    car: CarWay,
    sign: Option<CarSign>,
    rider: Option<RiderWay>,
}

fn has_scofflaw_speed_override(w: &WayInfo) -> bool {
    use sidewinder_core::graph::{W3_ALLEY, W3_FOOTWAY, W3_PEDESTRIAN, W3_PRIVATE, W3_WRONG_BWD, W3_WRONG_FWD};
    let extra = w.flags3 & (W3_FOOTWAY | W3_PEDESTRIAN | W3_PRIVATE | W3_ALLEY) != 0;
    let wrong_way = w.level == tags::QUIET && w.flags3 & (W3_WRONG_FWD | W3_WRONG_BWD) != 0;
    extra || wrong_way
}

/// A way's facts under its country's rules, or None when neither a bike nor
/// a walker may use it.
fn facts(tags: &[(&str, &str)], id: i64, date: crate::conditional::Date, rules: tags::Rules, strings: &Interner) -> Option<Facts> {
    let (info, on_network) = tags::way_info_in(tags, id, date, rules, &mut |s| strings.id(s))?;
    let differs = on_network.0.to_bits() != info.bike_speed_fwd.to_bits() || on_network.1.to_bits() != info.bike_speed_bwd.to_bits();
    let mut riding = None;
    if has_scofflaw_speed_override(&info) {
        let speeds = [tags::riding_speed_in(tags, rules, false), tags::riding_speed_in(tags, rules, true)];
        if speeds[0] != (info.bike_speed_fwd, info.bike_speed_bwd) || speeds[1] != on_network {
            riding = Some(speeds);
        }
    }
    let car = crate::car::facts(tags).unwrap_or_default();
    let sign = (car.flags & sidewinder_core::car::CAR_SIGNED != 0).then(|| CarSign {
        way: 0,
        destination: strings.id(tags.tag("destination").unwrap_or("")),
        destination_ref: strings.id(tags.tag("destination:ref").unwrap_or("")),
        junction_ref: strings.id(tags.tag("junction:ref").unwrap_or("")),
    });
    let rider = tags::rider_way_in(tags, id, date, rules, &info);
    let way_flags = tags::way_flags_in(tags, rules, &info);
    Some(Facts {
        car,
        sign,
        rider,
        way_sides: if info.foot != 0 { tags::way_sides(tags) } else { 0 },
        way_flags,
        info,
        on_network: differs.then_some(on_network),
        riding,
        facilities: tags::facility_facts_in(tags, date, rules, &mut |s| strings.id(s)),
    })
}

/// Pass 1 for one blob: what each way a bike or a walker may use is, with
/// its nodes, and the relations routing reads. Ways are read under the
/// default rules here; pass 3 rereads those in countries with other rules.
fn pass1(seq: usize, block: &Block, strings: &Interner, date: crate::conditional::Date) -> Result<Pass1> {
    let mut p = Pass1 { seq, ..Default::default() };
    p.bridges.read(block, seq)?;
    // Nodes first, or kinds out of order: it may hold nodes.
    p.has_nodes = block.kinds()?.is_some_and(|(first, _, rising)| first == Ty::Node || !rising);
    routable_ways(block, |id, tags, nodes| {
        p.routable += 1;
        let Some(f) = facts(tags, id, date, tags::Rules::default(), strings) else {
            return;
        };
        p.bridges.candidate(id, tags);
        if let Some(s) = f.on_network {
            p.on_network.push((p.ways.len() as u32, s));
        }
        if let Some(s) = f.riding {
            p.riding.push((p.ways.len() as u32, s));
        }
        for mut facility in f.facilities.into_iter().flatten() {
            facility.facts.way = p.ways.len() as u32;
            p.facilities.push(facility);
        }
        p.ids = Some(p.ids.map_or((id, id), |(lo, hi)| (lo.min(id), hi.max(id))));
        p.car_ways.push(f.car);
        if let Some(mut rider) = f.rider {
            rider.way = p.ways.len() as u32;
            p.rider.push(rider);
        }
        if let Some(mut sign) = f.sign {
            sign.way = p.ways.len() as u32;
            p.car_signs.push(sign);
        }
        p.way_sides.push(f.way_sides);
        if f.way_flags != 0 {
            p.way_flags.push((p.ways.len() as u32, f.way_flags));
        }
        p.ways.push(f.info);
        p.lens.push(nodes.len() as u32);
        p.nodes.extend_from_slice(nodes);
    })?;
    p.rels.read(block)?;
    Ok(p)
}

/// Pass 3 for one blob: the ways in `affected` (by id, with their index and
/// rules) read again under their country's rules.
/// Car facts/signs remain in pass-1 way order: their rules currently depend
/// only on explicit tags, not `Rules`. Country/urban car defaults are Step 7.
fn pass3(block: &Block, affected: &[(i64, u32, tags::Rules)], strings: &Interner, date: crate::conditional::Date, ways: &Ways) -> Result<Pass3> {
    let mut out = Pass3::default();
    let mut error = None;
    let mut written: Vec<(u32, WayInfo)> = Vec::new();
    routable_ways(block, |id, tags, _| {
        let Ok(k) = affected.binary_search_by_key(&id, |a| a.0) else { return };
        let (_, i, rules) = affected[k];
        out.done += 1;
        match facts(tags, id, date, rules, strings) {
            Some(f) => {
                if let Some(s) = f.on_network {
                    out.on_network.push((i, s));
                }
                if let Some(s) = f.riding {
                    out.riding.push((i, s));
                }
                for mut facility in f.facilities.into_iter().flatten() {
                    facility.facts.way = i;
                    out.facilities.push(facility);
                }
                out.way_sides.push((i, f.way_sides));
                if f.way_flags != 0 {
                    out.way_flags.push((i, f.way_flags));
                }
                if let Some(mut rider) = f.rider {
                    rider.way = i;
                    out.rider.push(rider);
                }
                written.push((i, f.info));
            }
            // Closed to everyone by its country's rules (a French trunk), but
            // kept: it's still traffic a route may cross.
            None => match ways.get(i as usize) {
                Ok(mut w) => {
                    use sidewinder_core::graph::{W_BIKE, W_BIKE_BWD, W_BIKE_FWD, W_FOOT, W3_CLOSED, W3_LEFT_HAND};
                    w.flags &= !(W_BIKE | W_BIKE_FWD | W_BIKE_BWD | W_FOOT);
                    w.foot = 0;
                    out.way_sides.push((i, 0));
                    w.flags3 = W3_CLOSED | if rules.left_hand { W3_LEFT_HAND } else { 0 };
                    written.push((i, w));
                }
                Err(e) => {
                    error.get_or_insert(e);
                }
            },
        }
    })?;
    if let Some(e) = error {
        return Err(e);
    }
    // A blob's ways are next to each other in the file: one write a run.
    written.sort_unstable_by_key(|w| w.0);
    for run in written.chunk_by(|a, b| b.0 == a.0 + 1) {
        let infos: Vec<WayInfo> = run.iter().map(|w| w.1).collect();
        ways.put(run[0].0 as usize, &infos)?;
    }
    Ok(out)
}

/// What pass 3 did in one blob: the ways it wrote, and their speed entries.
#[derive(Default)]
struct Pass3 {
    done: usize,
    on_network: Vec<(u32, (f32, f32))>,
    riding: Vec<(u32, [(f32, f32); 2])>,
    facilities: Vec<tags::BuildFacility>,
    way_sides: Vec<(u32, u8)>,
    way_flags: Vec<(u32, u32)>,
    rider: Vec<RiderWay>,
}

/// Pass 1's results in the file's order, as blobs finish on whichever core:
/// each blob's share is let go as soon as it's added.
struct Merge {
    bridges: crate::bridges::Collector,
    next: usize,
    early: BTreeMap<usize, Pass1>,
    routable: usize,
    /// The blocks read that hold nodes.
    has_nodes: Vec<usize>,
    /// Each block that has ways: its place in the file, and the lowest and
    /// highest id it kept.
    way_blobs: Vec<(usize, i64, i64)>,
    ways: Ways,
    /// Whether the ways came by id, as extracts list them.
    by_id: bool,
    last_id: i64,
    on_network: Vec<(u32, (f32, f32))>,
    riding: Vec<(u32, [(f32, f32); 2])>,
    facilities: Vec<tags::BuildFacility>,
    way_sides: Vec<u8>,
    way_flags: Vec<(u32, u32)>,
    car_ways: Vec<CarWay>,
    car_signs: Vec<CarSign>,
    rider: Vec<RiderWay>,
    way_start: Big<u32>,
    refs: Big<i64>,
    rels: Relations,
    error: Option<anyhow::Error>,
}

impl Merge {
    fn add(&mut self, p: Pass1) {
        self.early.insert(p.seq, p);
        while let Some(p) = self.early.remove(&self.next) {
            self.next += 1;
            if self.error.is_none()
                && let Err(e) = self.append(p)
            {
                self.error = Some(e);
            }
        }
    }

    fn append(&mut self, p: Pass1) -> Result<()> {
        self.bridges.append(p.bridges);
        self.routable += p.routable;
        if p.has_nodes {
            self.has_nodes.push(p.seq);
        }
        if let Some((lo, hi)) = p.ids {
            self.way_blobs.push((p.seq, lo, hi));
        }
        let base = self.ways.len() as u32;
        self.on_network.extend(p.on_network.iter().map(|&(i, s)| (base + i, s)));
        for w in &p.ways {
            self.by_id &= w.osm_id > self.last_id;
            self.last_id = w.osm_id;
        }
        self.riding.extend(p.riding.iter().map(|&(i, s)| (base + i, s)));
        self.facilities.extend(p.facilities.into_iter().map(|mut f| {
            f.facts.way += base;
            f
        }));
        self.car_ways.extend(p.car_ways);
        self.car_signs.extend(p.car_signs.into_iter().map(|mut s| {
            s.way += base;
            s
        }));
        self.rider.extend(p.rider.into_iter().map(|mut r| {
            r.way += base;
            r
        }));
        self.way_sides.extend(p.way_sides);
        self.way_flags.extend(p.way_flags.iter().map(|&(i, f)| (base + i, f)));
        self.ways.append(&p.ways)?;
        for &l in &p.lens {
            let at = self.way_start[self.way_start.len() - 1] as u64 + l as u64;
            if at >= NONE as u64 {
                bail!("more than {NONE} way nodes: more than a graph can index; build a smaller region");
            }
            self.way_start.push(at as u32);
        }
        self.refs.extend_from_slice(&p.nodes);
        self.rels.append(p.rels);
        Ok(())
    }
}

struct Pass2 {
    node_ids: Big<i64>,
    way_nodes: Big<u32>,
    node_coord: Big<[i32; 2]>,
    node_flags: Big<u16>,
    tagged_seam: Vec<u32>,
    car_exits: Vec<CarExit>,
}

fn read_pass1(
    pbf: &Pbf,
    path: &Path,
    scratch: &Path,
    strings: &Interner,
    date: crate::conditional::Date,
    pass1_blocks: &std::ops::Range<usize>,
    pass2_blocks: &std::ops::Range<usize>,
) -> Result<Merge> {
    let merge = Mutex::new(Merge {
        bridges: crate::bridges::Collector::default(),
        next: pass1_blocks.start,
        early: BTreeMap::new(),
        routable: 0,
        has_nodes: Vec::new(),
        way_blobs: Vec::new(),
        ways: Ways::create(scratch)?,
        by_id: true,
        last_id: i64::MIN,
        on_network: Vec::new(),
        riding: Vec::new(),
        facilities: Vec::new(),
        way_sides: Vec::new(),
        way_flags: Vec::new(),
        car_ways: Vec::new(),
        car_signs: Vec::new(),
        rider: Vec::new(),
        way_start: Big::copy_of(&[0]),
        refs: Big::with_capacity(0),
        rels: Relations::default(),
        error: None,
    });
    // Handed out in the file's order, so the blocks waiting in `early`
    // for the one before them stay few.
    pass1_blocks.clone().par_bridge().try_for_each(|seq| -> Result<()> {
        let p = pbf
            .with_block(seq, |block| pass1(seq, block, strings, date))
            .with_context(|| format!("pass 1 block {seq}"))?;
        merge.lock().expect("merge mutex poisoned").add(p);
        Ok(())
    })?;
    let mut m = merge.into_inner().expect("merge mutex poisoned");
    if let Some(e) = m.error.take() {
        return Err(e);
    }
    if let Some(&seq) = m.has_nodes.iter().find(|&&seq| !pass2_blocks.contains(&seq)) {
        bail!(
            "{}: block {seq} holds nodes after the ways start; the extract isn't sorted (osmium sort would fix it)",
            path.display()
        );
    }
    if !m.by_id {
        by_id(&mut m)?;
    }
    Ok(m)
}

fn read_pass2(
    pbf: &Pbf,
    pass1_start: usize,
    pass2_blocks: &std::ops::Range<usize>,
    refs: Big<i64>,
    bridge_ids: &[i64],
    strings: &Interner,
) -> Result<(Pass2, Vec<[i32; 2]>)> {
    let mut bridge_coords = vec![[i32::MIN; 2]; bridge_ids.len()];
    let bridge_found = Mutex::new(&mut bridge_coords);
    let mut node_ids = Big::copy_of(&refs);
    node_ids.par_sort_unstable();
    let unique = dedup(&mut node_ids);
    node_ids.truncate(unique);
    let n = node_ids.len();
    let mut way_nodes: Big<u32> = Big::zeroed(refs.len());
    way_nodes
        .par_iter_mut()
        .zip(refs.par_iter())
        .for_each(|(ix, id)| *ix = node_ids.binary_search(id).map_or(NONE, |i| i as u32));
    drop(refs);
    let mut node_coord: Big<[i32; 2]> = Big::filled(n, [i32::MIN, i32::MIN]);
    let mut flags: Big<u16> = Big::zeroed(n);
    let mut tagged_seam = Vec::new();
    let car_exits = Mutex::new(Vec::new());
    let found = Mutex::new((&mut node_coord[..], &mut flags[..], &mut tagged_seam));
    pass2_blocks.clone().into_par_iter().try_for_each(|seq| -> Result<()> {
        pbf.with_block(seq, |block| {
            // Only pass 2 reads the blocks before the ways start: they
            // must hold nothing else.
            if seq < pass1_start
                && let Some((_, last, _)) = block.kinds()?
                && last != Ty::Node
            {
                bail!("block {seq} holds ways or relations before the ways start; the extract isn't sorted (osmium sort would fix it)");
            }
            let mut out = Vec::new();
            let mut cursor = Cursor::default();
            let mut bridge_cursor = Cursor::default();
            let mut bridge_out = Vec::new();
            let mut block_exits = Vec::new();
            let mut tags = Vec::new();
            block.nodes(|id, lon, lat, node_tags| {
                if let Some(i) = bridge_cursor.find(bridge_ids, id) {
                    bridge_out.push((i, [lon, lat]));
                }
                if let Some(i) = cursor.find(&node_ids, id) {
                    tags.clear();
                    for t in block.tags(node_tags) {
                        tags.push(t.with_context(|| format!("node {id}"))?);
                    }
                    if let Some(exit) = car_exit(id, tags.iter().copied(), strings) {
                        block_exits.push(exit);
                    }
                    out.push((
                        i,
                        [lon, lat],
                        node_flags(tags.iter().copied()),
                        lon.unsigned_abs() == 1_800_000_000 && !tags.is_empty(),
                    ));
                }
                Ok(())
            })?;
            if !block_exits.is_empty() {
                car_exits.lock().expect("car_exits mutex poisoned").extend(block_exits);
            }
            if !bridge_out.is_empty() {
                let mut coords = bridge_found.lock().expect("bridge_coords mutex poisoned");
                for (i, p) in bridge_out {
                    coords[i as usize] = p;
                }
            }
            if !out.is_empty() {
                let mut nodes = found.lock().expect("nodes mutex poisoned");
                for (i, c, f, tagged) in out {
                    nodes.0[i as usize] = c;
                    nodes.1[i as usize] = f;
                    if tagged {
                        nodes.2.push(i);
                    }
                }
            }
            Ok(())
        })
        .with_context(|| format!("pass 2 block {seq}"))
    })?;
    let _ = bridge_found.into_inner();
    let _ = found.into_inner(); // ends the borrows (a Mutex has no Drop on Linux, so drop() is a lint there)
    way_nodes.par_iter_mut().for_each(|ix| {
        if node_coord[*ix as usize][0] == i32::MIN {
            *ix = NONE;
        }
    });
    Ok((
        Pass2 {
            node_ids,
            way_nodes,
            node_coord,
            node_flags: flags,
            tagged_seam,
            car_exits: car_exits.into_inner().expect("car_exits mutex poisoned"),
        },
        bridge_coords,
    ))
}

fn apply_country_rules(
    pbf: &Pbf,
    m: &mut Merge,
    way_nodes: &Big<u32>,
    node_coord: &Big<[i32; 2]>,
    strings: &Interner,
    date: crate::conditional::Date,
) -> Result<CountryStats> {
    // Country rules (countries.rs): each way takes the rules where its
    // middle node is. Pass 3 reads the ways in countries whose rules
    // aren't the default again, from just the blobs that hold them.
    // Rules never add or drop a way, so every index stays as it is.
    let t3 = std::time::Instant::now();
    let borders = crate::countries::Countries::load()?;
    let mut affected: Vec<(i64, u32, tags::Rules)> = Vec::new();
    // Ways by country, the last for none (at sea, or a gap in the borders).
    let mut counts = vec![0usize; borders.len() + 1];
    m.ways.each(|first, ways| {
        let at: Vec<Option<usize>> = ways
            .par_iter()
            .enumerate()
            .map(|(k, _)| {
                let i = first + k;
                let nodes = &way_nodes[m.way_start[i] as usize..m.way_start[i + 1] as usize];
                let mid = nodes.len() / 2;
                let node = nodes[mid..].iter().chain(nodes[..mid].iter().rev()).find(|&&n| n != NONE)?;
                let [x, y] = node_coord[*node as usize];
                borders.find(x as f64 * 1e-7, y as f64 * 1e-7)
            })
            .collect();
        for (k, (w, c)) in ways.iter().zip(at).enumerate() {
            counts[c.unwrap_or(borders.len())] += 1;
            let rules = c.map_or(tags::Rules::default(), |c| borders.rules_of(c));
            if !rules.is_default() {
                affected.push((w.osm_id, (first + k) as u32, rules));
            }
        }
        Ok(())
    })?;
    let mut by_country: HashMap<&str, usize> = HashMap::new();
    for (c, &n) in counts.iter().enumerate().filter(|(_, n)| **n > 0) {
        let id = if c < borders.len() { borders.id(c) } else { "" };
        *by_country.entry(id.split('-').next().unwrap_or(id)).or_default() += n;
    }
    let mut countries = CountryStats {
        ways: by_country.into_iter().map(|(id, n)| (id.to_string(), n)).collect(),
        reread: affected.len(),
        ..Default::default()
    };
    countries.ways.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    if !affected.is_empty() {
        // The ways are in id order, so `affected` is in id and index order.
        let ids: Vec<i64> = affected.iter().map(|a| a.0).collect();
        let wanted: Vec<usize> = m
            .way_blobs
            .iter()
            .filter(|&&(_, lo, hi)| ids.get(ids.partition_point(|&x| x < lo)).is_some_and(|&x| x <= hi))
            .map(|&(seq, _, _)| seq)
            .collect();
        countries.blobs = wanted.len();
        // Each blob writes its ways straight back to the scratch file;
        // gather their extra facts with the same way indices.
        let gathered = Mutex::new((0usize, Vec::new(), Vec::new(), None, Vec::new(), Vec::new(), Vec::new(), Vec::new()));
        let ways = &m.ways;
        // Just the blocks that hold them: a large region rereads only the
        // affected subregions' blocks, not the whole file.
        wanted.par_iter().for_each(|&seq| {
            let out = pbf
                .with_block(seq, |block| pass3(block, &affected, strings, date, ways))
                .with_context(|| format!("pass 3 block {seq}"));
            let mut g = gathered.lock().expect("pass 3 results mutex poisoned");
            match out {
                Ok(p) => {
                    g.0 += p.done;
                    g.1.extend(p.on_network);
                    g.2.extend(p.riding);
                    g.4.extend(p.facilities);
                    g.5.extend(p.way_sides);
                    g.6.extend(p.rider);
                    g.7.extend(p.way_flags);
                }
                Err(e) => {
                    g.3.get_or_insert(e);
                }
            }
        });
        let (done, on_network, riding, error, facilities, way_sides, rider, way_flags) = gathered.into_inner().expect("pass 3 results mutex poisoned");
        if let Some(e) = error {
            return Err(e.context("country rules: writing the ways read again"));
        }
        if done != affected.len() {
            bail!("country rules: read {done} of {} ways again", affected.len());
        }
        let redone = |i: u32| affected.binary_search_by_key(&i, |a| a.1).is_ok();
        for (i, byte) in way_sides {
            m.way_sides[i as usize] = byte;
        }
        m.way_flags.retain(|e| !redone(e.0));
        m.way_flags.extend(way_flags);
        m.way_flags.sort_unstable_by_key(|e| e.0);
        m.facilities.retain(|f| !redone(f.facts.way));
        m.facilities.extend(facilities);
        m.facilities.sort_unstable_by_key(|f| (f.facts.way, f.facts.against));
        m.on_network.retain(|e| !redone(e.0));
        m.riding.retain(|e| !redone(e.0));
        m.on_network.extend(on_network);
        m.riding.extend(riding);
        m.on_network.sort_unstable_by_key(|e| e.0);
        m.riding.sort_unstable_by_key(|e| e.0);
        m.rider.retain(|r| !redone(r.way));
        m.rider.extend(rider);
        m.rider.sort_unstable_by_key(|r| r.way);
    }
    countries.secs = t3.elapsed().as_secs_f64();
    Ok(countries)
}

fn apply_bridge_names(
    ways: &mut Ways,
    way_start: &Big<u32>,
    way_nodes: &Big<u32>,
    node_coord: &Big<[i32; 2]>,
    bridge_index: crate::bridges::Index,
    strings: &Interner,
) -> Result<()> {
    // Outline names enter the same name field as tags::street_name, after
    // country rereads and before string renumbering. Geometry/access stay put.
    let mut bridge_names = 0usize;
    ways.update(|first, ways| {
        for (i, w) in (first..).zip(ways.iter_mut()) {
            if w.name != 0 || !bridge_index.candidate(w.osm_id) {
                continue;
            }
            let ns = &way_nodes[way_start[i] as usize..way_start[i + 1] as usize];
            if ns.contains(&NONE) {
                continue;
            }
            let pts: Vec<_> = ns.iter().map(|&n| node_coord[n as usize].map(sidewinder_core::geo::to_deg)).collect();
            if let Some(name) = bridge_index.name(w.osm_id, &pts) {
                w.name = strings.id(name);
                bridge_names += 1;
            }
        }
    })?;
    drop(bridge_index);
    eprintln!("bridge outlines: named {bridge_names} ways");
    Ok(())
}

type FinalizedStrings = (
    Vec<sidewinder_core::graph::RidingSpeed>,
    Vec<sidewinder_core::graph::FacilityFacts>,
    Vec<u32>,
    Vec<u8>,
);

fn finalize_ways_and_strings(
    m: &mut Merge,
    way_nodes: &Big<u32>,
    node_coord: &Big<[i32; 2]>,
    car_exits: &mut Vec<CarExit>,
    strings: Interner,
) -> Result<FinalizedStrings> {
    let bike = networks(std::mem::take(&mut m.rels.bike));
    let foot = networks(std::mem::take(&mut m.rels.foot));
    let level = |on: &[(i64, u8)], id: i64| on.binary_search_by_key(&id, |e| e.0).map_or(0, |i| on[i].1);
    let mut on_network = m.on_network.iter().peekable();
    let mut riding = m.riding.iter().peekable();
    let mut riding_speeds = Vec::new();
    let mut facilities = m.facilities.iter().peekable();
    let mut facility_facts = Vec::new();
    let mut strings = strings.renumber();
    // Network membership changes speeds and priorities, not sidewalk
    // sides. The dense array keeps this way order through these updates.
    m.ways.update(|first, ways| {
        ways.par_iter_mut().for_each(|w| {
            w.bike_net = level(&bike, w.osm_id);
            w.foot_net = level(&foot, w.osm_id);
        });
        for (i, w) in (first..).zip(ways.iter_mut()) {
            if let Some(&&(j, (fwd, bwd))) = on_network.peek()
                && j as usize == i
            {
                on_network.next();
                if w.bike_net > 0 {
                    (w.bike_speed_fwd, w.bike_speed_bwd) = (fwd, bwd);
                }
            }
            let mut normal = [w.bike_speed_fwd, w.bike_speed_bwd];
            let mut opened = normal;
            if let Some(&&(j, speeds)) = riding.peek()
                && j as usize == i
            {
                riding.next();
                let (fwd, bwd) = speeds[usize::from(w.bike_net > 0)];
                opened = [fwd, bwd];
            }
            while let Some(f) = facilities.next_if(|f| f.facts.way as usize == i) {
                let mut facts = f.facts;
                if w.bike_net > 0 {
                    facts.speed = f.network_speed;
                }
                let direction = facts.against as usize;
                normal[direction] = facts.speed;
                // Only scofflaw liberties open a way. Preserve those speeds
                // separately, with the facility substituted.
                opened[direction] = if has_scofflaw_speed_override(w) {
                    f.riding[usize::from(w.bike_net > 0)]
                } else {
                    facts.speed
                };
                strings.string(&mut facts.surface);
                facility_facts.push(facts);
            }
            if opened.map(f32::to_bits) != normal.map(f32::to_bits) {
                riding_speeds.push(sidewinder_core::graph::RidingSpeed {
                    way: i as u32,
                    fwd: opened[0],
                    bwd: opened[1],
                });
            }
            // Duration is for the whole ferry way, even when junctions split it.
            // The unused backward speed holds its whole length, negative to
            // distinguish old graphs, which stored duration in both fields.
            if w.has(sidewinder_core::graph::W_FERRY) {
                let nodes = &way_nodes[m.way_start[i] as usize..m.way_start[i + 1] as usize];
                let coord = |n: u32| node_coord[n as usize].map(sidewinder_core::geo::to_deg);
                let length: f64 = nodes
                    .windows(2)
                    .filter(|p| p[0] != NONE && p[1] != NONE)
                    .map(|p| sidewinder_core::geo::haversine(coord(p[0]), coord(p[1])))
                    .sum();
                w.bike_speed_bwd = -(length as f32);
                let c = &mut m.car_ways[i];
                if c.flags & sidewinder_core::car::CAR_FERRY != 0 {
                    let kmh = crate::car::ferry_speed(length as f32, w.bike_speed_fwd).round().clamp(2.0, 40.0) as u8;
                    c.fwd = kmh;
                    c.bwd = kmh;
                }
            }
            strings.way(w);
        }
    })?;
    // Append car strings after every rider string: existing string IDs stay stable.
    for s in &mut m.car_signs {
        strings.string(&mut s.destination);
        strings.string(&mut s.destination_ref);
        strings.string(&mut s.junction_ref);
    }
    sort_and_dedup_car_exits(car_exits);
    for e in car_exits.iter_mut() {
        strings.string(&mut e.ref_);
        strings.string(&mut e.name);
    }
    let (str_offsets, str_bytes) = strings.finish();
    m.on_network = Vec::new();
    drop((bike, foot));
    Ok((riding_speeds, facility_facts, str_offsets, str_bytes))
}

impl Extract {
    /// Reads an extract. The ways wait in a scratch file in `scratch` until
    /// they're written out.
    pub fn read(path: &Path, scratch: &Path) -> Result<Extract> {
        Self::read_on(path, scratch, crate::conditional::Date::today())
    }

    /// As `read`, with a fixed UTC date for reproducible access decisions.
    pub fn read_on(path: &Path, scratch: &Path, date: crate::conditional::Date) -> Result<Extract> {
        let pbf = Pbf::open(path)?;
        // On a sorted extract (nodes, then ways, then relations), pass 1
        // unpacks only the blocks holding ways and relations, and pass 2
        // only those holding nodes. Every block is read by one pass or
        // both, and each pass checks that the blocks only it reads hold
        // nothing for the other, so an extract out of that order is an
        // error rather than a graph missing what it held.
        let ranges = pbf.ranges()?;
        let pass1_blocks = ranges.ways.start.min(ranges.relations.start)..pbf.len();
        let pass2_blocks = ranges.nodes.clone();
        if pass1_blocks.start > pass2_blocks.end {
            bail!(
                "{}: blocks {}..{} are read by neither pass",
                path.display(),
                pass2_blocks.end,
                pass1_blocks.start
            );
        }
        let strings = Interner::new();
        let mut m = read_pass1(&pbf, path, scratch, &strings, date, &pass1_blocks, &pass2_blocks)?;

        m.bridges.members(&pbf)?;
        let bridge_ids = m.bridges.node_ids();
        let refs = std::mem::replace(&mut m.refs, Big::with_capacity(0));
        let (mut p2, bridge_coords) = read_pass2(&pbf, pass1_blocks.start, &pass2_blocks, refs, &bridge_ids, &strings)?;
        let bridge_index = std::mem::take(&mut m.bridges).finish(&bridge_ids, &bridge_coords);
        drop((bridge_ids, bridge_coords));
        let countries = apply_country_rules(&pbf, &mut m, &p2.way_nodes, &p2.node_coord, &strings, date)?;

        apply_bridge_names(&mut m.ways, &m.way_start, &p2.way_nodes, &p2.node_coord, bridge_index, &strings)?;
        let (riding_speeds, facility_facts, str_offsets, str_bytes) =
            finalize_ways_and_strings(&mut m, &p2.way_nodes, &p2.node_coord, &mut p2.car_exits, strings)?;

        let mut extract = Extract {
            as_of: pbf.replication_timestamp.map(iso8601),
            ways_read: m.routable,
            countries,
            ways: m.ways,
            riding_speeds,
            facility_facts,
            way_sides: m.way_sides,
            way_flags: m.way_flags,
            car_ways: m.car_ways,
            car_signs: m.car_signs,
            car_exits: p2.car_exits,
            rider_ways: m.rider,
            restrictions: m.rels.restrictions,
            way_start: m.way_start,
            way_nodes: p2.way_nodes,
            node_ids: p2.node_ids,
            node_coord: p2.node_coord,
            node_flags: p2.node_flags,
            str_offsets,
            str_bytes,
        };
        extract.join_seam_endpoints(&pbf, &m.way_blobs, &p2.tagged_seam)?;
        Ok(extract)
    }

    /// Reconcile only unambiguous, untagged road ends at the exact date line.
    /// Keep both OSM ids sorted; remap references and restriction via ids to
    /// the lower id. The unused coordinate is discarded by junction building.
    fn join_seam_endpoints(&mut self, pbf: &Pbf, blobs: &[(usize, i64, i64)], tagged: &[u32]) -> Result<()> {
        let mut latitudes: BTreeMap<i32, Vec<u32>> = BTreeMap::new();
        for (i, &[x, y]) in self.node_coord.iter().enumerate() {
            if x == 1_800_000_000 || x == -1_800_000_000 {
                latitudes.entry(y).or_default().push(i as u32);
            }
        }
        latitudes.retain(|_, ns| ns.len() == 2 && self.node_coord[ns[0] as usize][0] == -self.node_coord[ns[1] as usize][0]);
        if latitudes.is_empty() {
            return Ok(());
        }
        let mut uses: HashMap<u32, Vec<(usize, usize)>> = latitudes.values().flatten().map(|&n| (n, Vec::new())).collect();
        for wi in 0..self.ways.len() {
            let start = self.way_start[wi] as usize;
            let end = self.way_start[wi + 1] as usize;
            for at in start..end {
                if let Some(used) = uses.get_mut(&self.way_nodes[at]) {
                    // Two uses already disqualify an end; cap memory at two.
                    if used.len() < 2 {
                        used.push((wi, at));
                    }
                }
            }
        }
        let endpoint = |n: u32| -> Option<usize> {
            if tagged.contains(&n) {
                return None;
            }
            let used = &uses[&n];
            if used.len() != 1 {
                return None;
            }
            let (wi, at) = used[0];
            let (start, end) = (self.way_start[wi] as usize, self.way_start[wi + 1] as usize);
            let other = if at == start {
                at + 1
            } else if at + 1 == end {
                at - 1
            } else {
                return None;
            };
            let other = self.way_nodes[other];
            if other == NONE {
                return None;
            }
            let x = self.node_coord[other as usize][0];
            let own = self.node_coord[n as usize][0];
            // Each street must approach from its own side, not run along the seam.
            (x != own && x.signum() == own.signum()).then_some(wi)
        };
        let pairs: Vec<_> = latitudes
            .values()
            .filter_map(|ns| {
                let (a, b) = (ns[0], ns[1]);
                let (wa, wb) = (endpoint(a)?, endpoint(b)?);
                (wa != wb).then_some((a, b, wa, wb))
            })
            .collect();
        if pairs.is_empty() {
            return Ok(());
        }
        let mut wanted: BTreeMap<usize, i64> = pairs.iter().flat_map(|&(_, _, a, b)| [(a, 0), (b, 0)]).collect();
        self.ways.each(|first, ws| {
            for (&wi, id) in wanted.range_mut(first..first + ws.len()) {
                *id = ws[wi - first].osm_id;
            }
            Ok(())
        })?;
        let mut identity: BTreeMap<i64, Option<Vec<String>>> = wanted.values().map(|&id| (id, None)).collect();
        // Reread only the candidate ways' blobs, preserving layer/level tags
        // which the routing WayInfo deliberately does not carry. No per-way
        // heap allocation is added to the ordinary continental import.
        let selected: Vec<usize> = blobs
            .iter()
            .filter(|&&(_, lo, hi)| identity.range(lo..=hi).next().is_some())
            .map(|b| b.0)
            .collect();
        for seq in selected {
            pbf.with_block(seq, |block| {
                block.ways(|w| {
                    if let Some(slot) = identity.get_mut(&w.id) {
                        let tags: HashMap<_, _> = block.tags(w.tags).collect::<Result<_>>()?;
                        let keys = ["highway", "name", "ref", "layer", "level", "bridge", "tunnel", "indoor", "location"];
                        *slot = Some(keys.iter().map(|k| tags.get(k).copied().unwrap_or("").to_owned()).collect());
                    }
                    Ok(())
                })
            })?;
        }
        let mut aliases = HashMap::new();
        for (a, b, wa, wb) in pairs {
            let (Some(ta), Some(tb)) = (&identity[&wanted[&wa]], &identity[&wanted[&wb]]) else {
                continue;
            };
            // A shared road name or reference, and matching structure, are
            // required. Coordinate coincidence alone must not join levels.
            if ta == tb && !ta[0].is_empty() && (!ta[1].is_empty() || !ta[2].is_empty()) {
                aliases.insert(b, a);
            }
        }
        if aliases.is_empty() {
            return Ok(());
        }
        for n in self.way_nodes.iter_mut() {
            if let Some(&to) = aliases.get(n) {
                *n = to;
            }
        }
        let ids: HashMap<_, _> = aliases.iter().map(|(&b, &a)| (self.node_ids[b as usize], self.node_ids[a as usize])).collect();
        for r in &mut self.restrictions {
            if let Some(&to) = ids.get(&r.via) {
                r.via = to;
            }
        }
        Ok(())
    }

    /// Nodes the ways use.
    pub fn nodes(&self) -> usize {
        self.node_ids.len()
    }
}

/// Drops repeats from a sorted list, as Vec::dedup does, and says how many
/// are left.
fn dedup(v: &mut [i64]) -> usize {
    let mut kept = v.len().min(1);
    for i in 1..v.len() {
        if v[i] != v[kept - 1] {
            v[kept] = v[i];
            kept += 1;
        }
    }
    kept
}

/// Puts the ways of a file that doesn't list them by id in that order, the
/// order the graph keeps them in (a way listed twice keeps the file's). It
/// holds them all in memory, but extracts come in order.
fn by_id(m: &mut Merge) -> Result<()> {
    let mut all = Vec::with_capacity(m.ways.len());
    m.ways.each(|_, ways| {
        all.extend_from_slice(ways);
        Ok(())
    })?;
    let mut order: Vec<u32> = (0..all.len() as u32).collect();
    order.par_sort_by_key(|&i| all[i as usize].osm_id);
    let mut place = vec![0u32; order.len()];
    for (k, &i) in order.iter().enumerate() {
        place[i as usize] = k as u32;
    }
    let mut way_start = Big::with_capacity(m.way_start.len());
    way_start.push(0u32);
    let mut refs = Big::with_capacity(m.refs.len());
    for &i in &order {
        let (a, b) = (m.way_start[i as usize] as usize, m.way_start[i as usize + 1] as usize);
        refs.extend_from_slice(&m.refs[a..b]);
        way_start.push(refs.len() as u32);
    }
    m.car_ways = order.iter().map(|&i| m.car_ways[i as usize]).collect();
    for s in &mut m.car_signs {
        s.way = place[s.way as usize];
    }
    m.car_signs.sort_unstable_by_key(|s| s.way);
    for r in &mut m.rider {
        r.way = place[r.way as usize];
    }
    m.rider.sort_unstable_by_key(|r| r.way);
    m.way_sides = order.iter().map(|&i| m.way_sides[i as usize]).collect();
    for e in &mut m.way_flags {
        e.0 = place[e.0 as usize];
    }
    m.way_flags.sort_unstable_by_key(|e| e.0);
    let sorted: Vec<WayInfo> = order.iter().map(|&i| all[i as usize]).collect();
    m.ways.update(|first, ways| ways.copy_from_slice(&sorted[first..first + ways.len()]))?;
    for e in &mut m.on_network {
        e.0 = place[e.0 as usize];
    }
    m.on_network.sort_unstable_by_key(|e| e.0);
    for e in &mut m.riding {
        e.0 = place[e.0 as usize];
    }
    m.riding.sort_unstable_by_key(|e| e.0);
    for f in &mut m.facilities {
        f.facts.way = place[f.facts.way as usize];
    }
    m.facilities.sort_unstable_by_key(|f| (f.facts.way, f.facts.against));
    (m.way_start, m.refs) = (way_start, refs);
    Ok(())
}
/// Every routable way with its own copy of the tags routing reads, and the
/// route networks the ways are on: for looking at what the file says about a
/// way (`sidewinder-tools tags`). The build reads leaner, with `Extract::read`.
pub struct RawData {
    pub ways: Vec<RawWay>,
    /// Way id → the most important bicycle route network it's on (4 international .. 1 local).
    pub bike_net: HashMap<i64, u8>,
    /// Way id → the most important walking route network it's on.
    pub foot_net: HashMap<i64, u8>,
    pub restrictions: Vec<Restriction>,
}

pub fn read(path: &Path) -> Result<RawData> {
    let pbf = Pbf::open(path)?;
    let ranges = pbf.ranges()?;
    let parts: Vec<(Vec<RawWay>, Relations)> = pbf.each(ranges.ways.start.min(ranges.relations.start)..pbf.len(), |seq, block| {
        let mut ways = Vec::new();
        let mut rels = Relations::default();
        routable_ways(block, |id, tags, nodes| {
            ways.push(RawWay {
                id,
                nodes: nodes.to_vec(),
                tags: tags.iter().map(|&(k, v)| (k.to_string(), v.to_string())).collect(),
            })
        })
        .with_context(|| format!("tags pass block {seq}"))?;
        rels.read(block).with_context(|| format!("tags pass block {seq}"))?;
        Ok((ways, rels))
    })?;
    let mut ways = Vec::new();
    let mut rels = Relations::default();
    for (w, r) in parts {
        ways.extend(w);
        rels.append(r);
    }
    ways.par_sort_unstable_by_key(|w| w.id);
    Ok(RawData {
        ways,
        bike_net: networks(rels.bike).into_iter().collect(),
        foot_net: networks(rels.foot).into_iter().collect(),
        restrictions: rels.restrictions,
    })
}

fn sort_and_dedup_car_exits(car_exits: &mut Vec<CarExit>) {
    car_exits.sort_unstable_by_key(|e| e.node);
    car_exits.dedup_by_key(|e| e.node);
}

fn car_exit<'a>(node: i64, tags: impl Iterator<Item = (&'a str, &'a str)>, strings: &Interner) -> Option<CarExit> {
    let (mut exit, mut ref_, mut name) = (false, "", "");
    for (k, v) in tags {
        match k {
            "highway" => exit = v == "motorway_junction",
            "ref" => ref_ = v,
            "name" => name = v,
            _ => {}
        }
    }
    exit.then(|| CarExit {
        node,
        location: NONE,
        point: NONE,
        ref_: strings.id(ref_),
        name: strings.id(name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires local Missouri PBF and target/car-facts/mo-new.swmap"]
    fn every_missouri_exit_has_its_exact_imported_route_location() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let ex = Extract::read(&root.join("data/osm/missouri-latest.osm.pbf"), &root.join("target")).unwrap();
        let g = sidewinder_core::graph::load(&root.join("target/car-facts/mo-new.swmap")).unwrap();
        assert_eq!(g.car_exits.len(), ex.car_exits.len());
        let mut geometry = 0;
        for exit in g.car_exits {
            let ix = ex.node_ids.binary_search(&exit.node).unwrap();
            let actual = if exit.point == NONE {
                assert_eq!(g.node_osm[exit.location as usize], exit.node);
                g.node_coord[exit.location as usize]
            } else {
                geometry += 1;
                g.edge_points(exit.location as usize)[exit.point as usize]
            };
            assert_eq!(actual, ex.node_coord[ix], "exit {}", exit.node);
        }
        eprintln!("located {} Missouri exits, {geometry} on geometry-only nodes", g.car_exits.len());
    }

    #[test]
    #[ignore = "requires round-one Missouri and California maps under target/car-facts"]
    fn reviewed_connectivity_rules_on_unchanged_round_one_facts() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        for r in ["mo", "ca"] {
            let g = sidewinder_core::graph::load(&root.join(format!("target/car-facts/{r}-round1.swmap"))).unwrap();
            let (rows, areas, pieces) = crate::car_network::ends(&g);
            let (_, sccs, islands) = crate::car_network::islands(&g);
            eprintln!(
                "{r} unchanged round-one facts: {pieces} enclosed, {} ends rows, {areas} areas, {sccs} small SCCs, {islands} island stretches",
                rows.len()
            );
        }
    }

    #[test]
    fn car_flags_do_not_change_rider_flags_or_consume_the_top_bit() {
        use sidewinder_core::kinds::{N_BLOCKS_CAR, N_CAR_BAN};
        assert_eq!(N_BLOCKS_CAR | N_CAR_BAN, 12288);
        for barrier in ["bollard", "block", "fence", "gate", "toll_booth", "cattle_grid", "border_control"] {
            let tags = [("barrier", barrier)];
            let f = node_flags(tags.into_iter());
            let opened = node_flags(tags.into_iter().chain([("motorcar", "yes")]));
            assert_eq!(f & !N_BLOCKS_CAR, opened);
            assert_eq!(f & 32768, 0);
            assert_eq!(f & N_BLOCKS_CAR != 0, matches!(barrier, "bollard" | "block" | "fence"));
        }
        assert_eq!(node_flags([("barrier", "gate"), ("access", "private")].into_iter()) & N_BLOCKS_CAR, 0);
    }

    #[test]
    fn a_gate_says_when_only_its_private_access_blocks_a_mode() {
        use sidewinder_core::kinds::{N_PRIVATE_BIKE, N_PRIVATE_FOOT};
        let flags = |t: &[(&str, &str)]| node_flags(t.iter().copied());
        let resident = flags(&[("barrier", "gate"), ("access", "private")]);
        let forbidden = flags(&[("barrier", "gate"), ("access", "private"), ("bicycle", "no"), ("foot", "no")]);
        // Today's bits are as before: both block bikes and walkers, not cars.
        let mask = !(N_PRIVATE_BIKE | N_PRIVATE_FOOT);
        assert_eq!(resident & mask, forbidden & mask);
        assert_eq!(resident & (N_BLOCKS_BIKE | N_BLOCKS_FOOT), N_BLOCKS_BIKE | N_BLOCKS_FOOT);
        assert_eq!(resident & sidewinder_core::kinds::N_BLOCKS_CAR, 0);
        // The new ones tell them apart, mode by mode.
        assert_eq!(resident & (N_PRIVATE_BIKE | N_PRIVATE_FOOT), N_PRIVATE_BIKE | N_PRIVATE_FOOT);
        assert_eq!(forbidden & (N_PRIVATE_BIKE | N_PRIVATE_FOOT), 0);
        let walkers = flags(&[("barrier", "gate"), ("access", "private"), ("bicycle", "no")]);
        assert_eq!(walkers & (N_PRIVATE_BIKE | N_PRIVATE_FOOT), N_PRIVATE_FOOT);
        let kissing = flags(&[("barrier", "kissing_gate"), ("access", "private")]);
        assert_eq!(
            kissing & (N_PRIVATE_BIKE | N_PRIVATE_FOOT),
            N_PRIVATE_FOOT,
            "a kissing gate blocks bikes anyway"
        );
        let opened = flags(&[("barrier", "gate"), ("access", "private"), ("foot", "yes")]);
        assert_eq!(opened & (N_BLOCKS_FOOT | N_PRIVATE_FOOT), 0);
        assert_eq!(flags(&[("barrier", "gate")]) & (N_PRIVATE_BIKE | N_PRIVATE_FOOT), 0);
        assert_eq!(flags(&[("barrier", "fence"), ("access", "private")]) & (N_PRIVATE_BIKE | N_PRIVATE_FOOT), 0);
    }

    #[test]
    fn unmarked_crossings_and_stop_signs() {
        let unmarked = |tags: &[(&str, &str)]| node_flags(tags.iter().copied()) & N_CROSSING_UNMARKED != 0;
        // A crossing with no crossing=* defaults to unmarked when neither signals nor markings are present.
        assert!(unmarked(&[("highway", "crossing")]));
        assert!(unmarked(&[("highway", "crossing"), ("crossing", "unmarked")]));
        assert!(unmarked(&[("highway", "crossing"), ("crossing", "no")]));
        assert!(unmarked(&[("highway", "traffic_signals"), ("crossing:markings", "no")]));
        assert!(unmarked(&[("highway", "crossing"), ("footway", "crossing")]));
        for marked in [
            &[("highway", "crossing"), ("crossing", "uncontrolled")][..],
            &[("highway", "crossing"), ("crossing", "marked")],
            &[("highway", "crossing"), ("crossing", "traffic_signals")],
            &[("highway", "crossing"), ("crossing:signals", "yes")],
            &[("highway", "crossing"), ("crossing:markings", "zebra")],
            &[("highway", "crossing"), ("crossing", "unmarked"), ("crossing:markings", "yes")],
            &[("railway", "level_crossing"), ("crossing", "no")],
            // Nodes without a primary feature tag (highway, crossing, railway, barrier, ford) are not crossings.
            &[("crossing:markings", "no")],
            &[("highway", "traffic_signals")],
        ] {
            assert!(!unmarked(marked), "{marked:?}");
        }
        assert_ne!(
            node_flags([("highway", "crossing")].into_iter()) & N_CROSSING,
            0,
            "a junction, so the stretches either side get it"
        );
        // An all-way stop, and a stop sign that says nothing of the others.
        let all = node_flags([("highway", "stop"), ("stop", "all")].into_iter());
        assert_eq!(all & (N_STOP | N_STOP_ALL), N_STOP | N_STOP_ALL);
        assert_eq!(node_flags([("highway", "stop")].into_iter()) & N_STOP_ALL, 0);
        assert_eq!(node_flags([("highway", "stop"), ("stop", "minor")].into_iter()) & N_STOP_ALL, 0);
    }

    #[test]
    fn network_levels_and_barrier_overrides() {
        assert_eq!(network_level("icn", true), 4);
        assert_eq!(network_level("NCN", true), 3);
        assert_eq!(network_level("rcn", true), 2);
        assert_eq!(network_level("lcn", true), 1);
        assert_eq!(network_level("", true), 1);
        assert_eq!(network_level("iwn", false), 4);
        assert_eq!(network_level("nwn", false), 3);
        assert_eq!(network_level("RWN", false), 2);
        assert_eq!(network_level("lwn", false), 1);
        assert_eq!(network_level("custom", false), 1);

        let dismount = node_flags([("barrier", "kissing_gate"), ("bicycle", "dismount")].into_iter());
        assert_eq!(dismount & (N_BARRIER | N_BLOCKS_BIKE | N_BLOCKS_FOOT), N_BARRIER);
        let wall_foot = node_flags([("barrier", "wall"), ("foot", "yes")].into_iter());
        assert_eq!(wall_foot & (N_BARRIER | N_BLOCKS_BIKE | N_BLOCKS_FOOT), N_BARRIER | N_BLOCKS_BIKE);
    }

    #[test]
    fn finds_nodes_in_order_and_out_of_it() {
        let ids: Vec<i64> = (0..1000).map(|i| i * 3).collect();
        let mut c = Cursor::default();
        for id in [0, 3, 4, 300, 301, 2997, 2998, 5000, 6, 6, 1500, 2] {
            assert_eq!(c.find(&ids, id), ids.binary_search(&id).ok().map(|i| i as u32), "{id}");
        }
        assert_eq!(Cursor::default().find(&[], 7), None);
    }

    #[test]
    fn numbers_strings_in_the_order_ways_come() {
        let strings = Interner::new();
        let way = |name: &str, ref_: &str| WayInfo {
            name: strings.id(name),
            ref_: strings.id(ref_),
            ..Default::default()
        };
        // Met in another order than the ways'.
        let (c, b, a) = (way("Grand", "US 66"), way("Arsenal", ""), way("Grand", "MO 30"));
        let mut ways = [a, b, c];
        let mut strings = strings.renumber();
        for w in &mut ways {
            strings.way(w);
        }
        let (offsets, bytes) = strings.finish();
        let text = |i: u32| std::str::from_utf8(&bytes[offsets[i as usize] as usize..offsets[i as usize + 1] as usize]).unwrap();
        let ids: Vec<(u32, u32)> = ways.iter().map(|w| (w.name, w.ref_)).collect();
        assert_eq!(ids, [(1, 2), (3, 0), (1, 4)]);
        assert_eq!([text(0), text(1), text(2), text(3), text(4)], ["", "Grand", "MO 30", "Arsenal", "US 66"]);
    }

    #[test]
    fn a_way_on_two_routes_takes_the_bigger_network() {
        assert_eq!(networks(vec![(7, 1), (3, 2), (7, 3), (7, 2)]), [(3, 2), (7, 3)]);
    }

    #[test]
    fn routable_ways_rejects_node_ref_delta_overflow() {
        fn varint(mut v: u64) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if v == 0 {
                    break;
                }
            }
            out
        }
        fn field(num: u64, data: &[u8]) -> Vec<u8> {
            let mut out = varint((num << 3) | 2);
            out.extend(varint(data.len() as u64));
            out.extend_from_slice(data);
            out
        }
        fn zigzag(v: i64) -> Vec<u8> {
            varint(((v << 1) ^ (v >> 63)) as u64)
        }
        let mut refs = zigzag(i64::MAX);
        refs.extend(zigzag(1));
        let strings: Vec<u8> = ["", "highway", "residential"].iter().flat_map(|s| field(1, s.as_bytes())).collect();
        let mut way = varint(1 << 3);
        way.extend(varint(1));
        way.extend(field(2, &[1]));
        way.extend(field(3, &[2]));
        way.extend(field(8, &refs));
        let mut block = field(1, &strings);
        block.extend(field(2, &field(3, &way)));

        let header_data: Vec<u8> = field(4, b"OsmSchema-V0.6");
        let mut file_bytes = Vec::new();
        for (kind, data) in [("OSMHeader", header_data), ("OSMData", block)] {
            let blob = field(1, &data);
            let mut hdr = field(1, kind.as_bytes());
            hdr.extend(varint(3 << 3));
            hdr.extend(varint(blob.len() as u64));
            file_bytes.extend_from_slice(&(hdr.len() as u32).to_be_bytes());
            file_bytes.extend(hdr);
            file_bytes.extend(blob);
        }
        let path = std::env::temp_dir().join(format!("sidewinder-osm-ref-overflow-{}.osm.pbf", std::process::id()));
        std::fs::write(&path, &file_bytes).unwrap();
        let pbf = Pbf::open(&path).unwrap();
        let err = pbf.with_block(0, |b| routable_ways(b, |_, _, _| {})).unwrap_err().to_string();
        std::fs::remove_file(&path).unwrap();
        assert!(err.contains("overflows i64"), "{err}");
    }

    #[test]
    fn dedups_car_exits_by_node_for_strict_ordering() {
        let exit = |node: i64, ref_: u32| CarExit {
            node,
            location: NONE,
            point: NONE,
            ref_,
            name: 0,
        };
        let mut exits = vec![exit(30, 1), exit(10, 2), exit(20, 3), exit(10, 4), exit(30, 5)];
        sort_and_dedup_car_exits(&mut exits);
        let nodes: Vec<i64> = exits.iter().map(|e| e.node).collect();
        assert_eq!(nodes, [10, 20, 30]);
        assert!(exits.windows(2).all(|w| w[0].node < w[1].node));
    }

    #[test]
    fn ways_in_order_reads_reordered_batches_and_checks_bounds() {
        let way = |osm_id: i64| WayInfo { osm_id, ..Default::default() };
        let ways = Ways::for_test(&[way(100), way(200), way(300)]);
        let mut seen = Vec::new();
        ways.in_order(&[2, 0, 1], |first, ws| {
            assert_eq!(first, 0);
            seen.extend(ws.iter().map(|w| w.osm_id));
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, [300, 100, 200]);
        assert!(ways.in_order(&[3], |_, _| Ok(())).is_err());

        // A truncated scratch file fails cleanly via try_cast_slice instead of panicking.
        ways.file.set_len(1).unwrap();
        assert!(ways.in_order(&[0], |_, _| Ok(())).is_err());
    }

    #[test]
    fn relations_read_defers_non_restrictions_and_keeps_valid_restrictions() {
        fn varint(mut v: u64) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if v == 0 {
                    break;
                }
            }
            out
        }
        fn field(num: u64, data: &[u8]) -> Vec<u8> {
            let mut out = varint((num << 3) | 2);
            out.extend(varint(data.len() as u64));
            out.extend_from_slice(data);
            out
        }
        fn zigzag(v: i64) -> Vec<u8> {
            varint(((v << 1) ^ (v >> 63)) as u64)
        }
        fn packed_varints(num: u64, vals: &[u64]) -> Vec<u8> {
            let body: Vec<u8> = vals.iter().flat_map(|&v| varint(v)).collect();
            field(num, &body)
        }
        fn packed_sints(num: u64, vals: &[i64]) -> Vec<u8> {
            let body: Vec<u8> = vals.iter().flat_map(|&v| zigzag(v)).collect();
            field(num, &body)
        }
        // String table indices: 0="", 1="type", 2="multipolygon", 3="restriction",
        // 4="no_left_turn", 5="except", 6="bicycle", 7="route", 8="ncn",
        // 9="network", 10="from", 11="via", 12="to", 13="restriction:motorcar",
        // 14="no_u_turn".
        let table = [
            "",
            "type",
            "multipolygon",
            "restriction",
            "no_left_turn",
            "except",
            "bicycle",
            "route",
            "ncn",
            "network",
            "from",
            "via",
            "to",
            "restriction:motorcar",
            "no_u_turn",
        ];
        let strings: Vec<u8> = table.iter().flat_map(|s| field(1, s.as_bytes())).collect();
        let make_rel = |id: u64, keys: &[u64], vals: &[u64], roles: &[u64], memids: &[i64], types: &[u64]| -> Vec<u8> {
            let mut rel = varint(1 << 3);
            rel.extend(varint(id));
            rel.extend(packed_varints(2, keys));
            rel.extend(packed_varints(3, vals));
            rel.extend(packed_varints(8, roles));
            rel.extend(packed_sints(9, memids));
            rel.extend(packed_varints(10, types));
            field(4, &rel)
        };
        // Relation 1: non-restriction (multipolygon) with restriction-like tags -> ignored.
        let r1 = make_rel(1, &[1, 3, 5], &[2, 4, 6], &[10], &[100], &[1]);
        // Relation 2: bicycle route -> recorded in bike route list.
        let r2 = make_rel(2, &[1, 7, 9], &[7, 6, 8], &[0, 0], &[200, 50], &[1, 1]);
        // Relation 3: incomplete restriction (missing `to` member) -> ignored.
        let r3 = make_rel(3, &[1, 3], &[3, 4], &[10, 11], &[300, 100], &[1, 0]);
        // Relation 4: complete restriction with except + car_kind.
        let r4 = make_rel(4, &[1, 3, 13, 5], &[3, 4, 14, 6], &[10, 11, 12], &[400, 50, 50], &[1, 0, 1]);

        let mut group = Vec::new();
        for r in [r1, r2, r3, r4] {
            group.extend(r);
        }
        let mut block = field(1, &strings);
        block.extend(field(2, &group));

        let header_data: Vec<u8> = field(4, b"OsmSchema-V0.6");
        let mut file_bytes = Vec::new();
        for (kind, data) in [("OSMHeader", header_data), ("OSMData", block)] {
            let blob = field(1, &data);
            let mut hdr = field(1, kind.as_bytes());
            hdr.extend(varint(3 << 3));
            hdr.extend(varint(blob.len() as u64));
            file_bytes.extend_from_slice(&(hdr.len() as u32).to_be_bytes());
            file_bytes.extend(hdr);
            file_bytes.extend(blob);
        }
        let path = std::env::temp_dir().join(format!("sidewinder-osm-relations-{}.osm.pbf", std::process::id()));
        std::fs::write(&path, &file_bytes).unwrap();
        let mut rels = Relations::default();
        let res = Pbf::open(&path).and_then(|pbf| pbf.with_block(0, |b| rels.read(b)));
        let _ = std::fs::remove_file(&path);
        res.unwrap();

        assert_eq!(rels.bike, [(200, 3), (250, 3)]);
        assert!(rels.foot.is_empty());
        assert_eq!(rels.restrictions.len(), 1);
        let r = &rels.restrictions[0];
        assert_eq!((r.from, r.via, r.to), (400, 450, 500));
        assert_eq!(r.kind, "no_left_turn");
        assert_eq!(r.car_kind, "no_u_turn");
        assert_eq!(r.except, "bicycle");
        assert!(!r.ambiguous_members);
    }
}
