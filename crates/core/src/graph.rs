//! The routing graph: junctions, the stretches of way between them, and what
//! each stretch is.
//!
//! Everything is a flat array of plain numbers, written to one file (`.swmap`,
//! magic `SWMAP004`) and read back by memory-mapping it: loading is instant,
//! and a server holds only the pages its routes touch. A stretch ("edge") runs
//! between two junctions ("nodes") and can be travelled both ways: direction
//! `de = edge * 2` goes from `edge_from` to `edge_to`, `edge * 2 + 1` back.
//! Whether a bike may go that way is the cost model's business, not the graph's.

pub use crate::geo::{bearing, haversine, point_along, to_deg};
use crate::kinds::{Climb, RoadClass};
use crate::sections::{self, MappedSections};
use crate::sha256;
use anyhow::{Context, Result, bail, ensure};
use bytemuck::{Pod, Zeroable};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

pub const NONE: u32 = u32::MAX;

// Way flags.
pub const W_BIKE: u8 = 1;
pub const W_BIKE_FWD: u8 = 2;
pub const W_BIKE_BWD: u8 = 4;
pub const W_FOOT: u8 = 8;
pub const W_ROUNDABOUT: u8 = 16;
pub const W_TUNNEL: u8 = 32;
pub const W_BRIDGE: u8 = 64;
pub const W_FERRY: u8 = 128;
// Way flags, second byte.
pub const W2_SIDEWALK: u8 = 1;
pub const W2_CROSSING: u8 = 2;
pub const W2_LIT: u8 = 4;
pub const W2_AREA: u8 = 8;
/// A mapped access condition, including schedules the build cannot evaluate.
pub const W2_CONDITIONAL: u8 = 16;
pub const W2_CROSSING_MARKED: u8 = 32;
pub const W2_CROSSING_UNMARKED: u8 = 64;
pub const W2_CROSSING_SIGNALS: u8 = 128;

/// Alleycat / Scofflaw and regional way facts.
pub const W3_ALLEY: u8 = 1;
pub const W3_PRIVATE: u8 = 2;
pub const W3_FOOTWAY: u8 = 4;
pub const W3_CLOSED: u8 = 8;
/// On closed motorway ways these two direction bits retain explicit motor
/// one-way facts for crossing descriptions; W3_CLOSED still blocks riders.
pub const W3_WRONG_FWD: u8 = 16;
pub const W3_WRONG_BWD: u8 = 32;
pub const W3_PEDESTRIAN: u8 = 64;
/// The way is in a country that drives on the left, so a right turn is the
/// one across traffic.
pub const W3_LEFT_HAND: u8 = 128;

/// Explicit ferry metadata in v4 graphs (replaces overloading ferry duration and
/// negative length into `WayInfo::bike_speed_fwd/bwd`). Sorted by `way`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq)]
pub struct FerryInfo {
    /// Way index in `Graph::ways`.
    pub way: u32,
    /// Tagged ferry duration in seconds (`f32::NAN` when untagged).
    pub duration_s: f32,
    /// Whole ferry way length in metres (even when junctions split the way;
    /// 0.0 falls back to the stretch length).
    pub length_m: f32,
    /// Reserved for future ferry attributes (0 in v4).
    pub flags: u32,
}

/// Riding speeds only where opening a way changes its ordinary bike speed.
/// Sorted by `way`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug)]
pub struct RidingSpeed {
    pub way: u32,
    pub fwd: f32,
    pub bwd: f32,
}

/// An attached lane/track's effective facts in one direction. Missing own
/// facts inherit the road at build time. Optional, sorted by (way, against).
/// Two records at most per way; exact f32 speeds and the same encodings as
/// WayInfo. All 16 bytes are explicit (including the reserved zero byte).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug)]
pub struct FacilityFacts {
    pub way: u32,
    pub surface: u32,
    pub speed: f32,
    pub smoothness: u8,
    pub max_width: u8,
    pub against: u8,
    pub _pad: u8,
}

/// A sidewalk on one physical side of an OSM way. Separate sidewalks and
/// explicitly absent sidewalks share Absent; neither is attached to the road.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Unknown,
    Attached,
    Absent,
}

impl Side {
    fn from_bits(bits: u8) -> Self {
        match bits & 3 {
            1 => Self::Attached,
            2 => Self::Absent,
            _ => Self::Unknown, // 3 is reserved.
        }
    }
}

/// What a way is, once, shared by all its stretches.
///
/// In v4 graphs, spare per-way flags live in the parallel `way_flags: [u32]`
/// section (32 spare bits per way) and ferry duration/length live in the sparse
/// `ferries: [FerryInfo]` section rather than overloading `bike_speed_fwd/bwd`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug)]
pub struct WayInfo {
    pub osm_id: i64,
    pub name: u32,
    pub ref_: u32,
    pub surface: u32,
    /// Posted speed in km/h each way along the way; NaN when it isn't posted.
    pub maxspeed_fwd: f32,
    pub maxspeed_bwd: f32,
    /// Base bike priority (1.0 neutral).
    pub bike_priority: f32,
    /// Base bike speed each way (km/h, before hills; 0 on ferries in v4).
    pub bike_speed_fwd: f32,
    pub bike_speed_bwd: f32,
    pub road_class: u8,
    pub link: u8,
    /// Lanes tagged (0 when not).
    pub lanes: u8,
    /// Bicycle route network: 0 none, 1 local .. 4 international.
    pub bike_net: u8,
    pub foot_net: u8,
    pub flags: u8,
    pub flags2: u8,
    /// Bike infrastructure (`kinds::INFRA_*`).
    pub infra: u8,
    /// How busy it is: `kinds::QUIET`, `MODERATE`, `BUSY`.
    pub level: u8,
    /// mtb:scale + 1, sac_scale rank (0 when missing).
    pub mtb: u8,
    pub sac: u8,
    pub smoothness: u8,
    /// Which ways along the way someone on foot may go: `FOOT_FWD`, `FOOT_BWD`.
    pub foot: u8,
    /// Base foot priority code (10 neutral), for the way off
    /// any walking route; on one, it counts as 10.
    pub foot_priority: u8,
    /// Width in decimetres (maxwidth, maxwidth:physical or width), `NO_WIDTH` when not tagged.
    pub max_width: u8,
    /// Alleycat/Scofflaw permissions and left-hand traffic flag.
    pub flags3: u8,
}

pub const FOOT_FWD: u8 = 1;
pub const FOOT_BWD: u8 = 2;
/// No width tagged, or 12.7 m or more (treated as unbounded width).
pub const NO_WIDTH: u8 = 255;

impl WayInfo {
    /// The bike infrastructure for travel along the way as drawn (`against`
    /// false) or against it.
    pub fn infra_for(&self, against: bool) -> u8 {
        if self.infra & crate::kinds::INFRA_BY_DIRECTION == 0 {
            return self.infra;
        }
        if against { (self.infra >> 3) & 7 } else { self.infra & 7 }
    }
    /// The better of the two directions: the way as a whole.
    pub fn infra_best(&self) -> u8 {
        self.infra_for(false).max(self.infra_for(true))
    }
    pub fn rc(&self) -> RoadClass {
        RoadClass::from_u8(self.road_class)
    }
    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
    pub fn has3(&self, flag: u8) -> bool {
        self.flags3 & flag != 0
    }
    pub fn has2(&self, flag: u8) -> bool {
        self.flags2 & flag != 0
    }
    /// Car-only arms ignored by median chains and merged crossing names.
    pub fn is_car_only_non_trunk(&self) -> bool {
        self.rc() != RoadClass::Trunk && !self.has(W_BIKE | W_FOOT) && self.has3(W3_CLOSED)
    }
    /// Posted speed in the direction of travel (None when not posted).
    pub fn maxspeed(&self, backward: bool) -> Option<f32> {
        let v = if backward { self.maxspeed_bwd } else { self.maxspeed_fwd };
        (!v.is_nan()).then_some(v)
    }
}

#[doc(hidden)]
pub type NearbyStops = Arc<(Vec<u32>, Vec<u32>)>;

pub struct Graph {
    /// Canonical 16-byte SHA-256 content digest identifying this graph across
    /// all v4 sidecars (`.areas`, `.hier`, `.hier.<hash>`, `.transit`).
    pub graph_id: [u8; 16],

    pub car_ways: &'static [crate::car::CarWay],
    pub car_signs: &'static [crate::car::CarSign],
    pub car_exits: &'static [crate::car::CarExit],
    /// Geometry exits indexed by stretch, initialized on the first departure.
    pub car_exit_index: OnceLock<Vec<usize>>,
    pub car_turn_bans: &'static [[u32; 2]],
    pub car_via_states: &'static [u32],
    pub car_via_turns: &'static [[u32; 3]],
    pub car_via_back: &'static [[u32; 2]],
    pub car_via_clones: &'static [[u32; 2]],
    pub car_ends: &'static [[u32; 2]],
    pub car_islands: &'static [u32],

    /// Private streets for riders: each street's opened rider facts, sorted by
    /// way; the bike's and the walker's ends-only areas, sparse [stretch, area]
    /// sorted by stretch; a bit per stretch that is ends-only (bikes', then
    /// walkers'); and a bit per stretch on an island of the opened network.
    pub rider_ways: &'static [crate::rider_ends::RiderWay],
    pub bike_ends: &'static [[u32; 2]],
    pub foot_ends: &'static [[u32; 2]],
    pub rider_end_bits: &'static [u32],
    pub rider_islands: &'static [u32],
    /// A bit per stretch in a bike area (`bike_ends`), worked out on first use.
    pub rider_area_bits: OnceLock<Vec<u32>>,

    /// Always true for v4 graphs (retained for health compatibility).
    pub car_roads: bool,
    /// Startup indexes. Coverage bounds are exact junction bounds in OSM units.
    pub coverage: &'static [[i32; 3]],
    pub coverage_bbox: &'static [[i32; 4]],
    pub area: &'static [[i32; 3]],
    pub cross_streets: &'static [crate::crossings::Piece],
    pub cross_bridges: &'static [crate::crossings::Piece],
    pub cross_lights: &'static [crate::crossings::Piece],
    pub cross_stops: &'static [crate::crossings::Piece],
    /// A bit per junction: a signal within `cost::SIGNAL_RADIUS_M`.
    pub near_signals: &'static [u32],
    pub node_coord: &'static [[i32; 2]],
    /// Per-junction flags (low 16 bits = `kinds::N_*`, high 16 bits spare in v4).
    pub node_flags: &'static [u32],
    pub node_osm: &'static [i64],
    pub edge_from: &'static [u32],
    pub edge_to: &'static [u32],
    pub edge_way: &'static [u32],
    pub edge_len: &'static [f32],
    pub edge_geom: &'static [u32],
    pub geom: &'static [[i32; 2]],
    pub edge_climb: &'static [Climb],
    /// Elevation at each line point, decimetres (`i16::MIN` where unknown).
    pub geom_ele: &'static [i16],
    pub first_out: &'static [u32],
    pub arc_de: &'static [u32],
    /// Banned bike turns, sorted by (arrival direction, departure direction).
    pub turn_bans: &'static [[u32; 2]],
    /// Optional sequence restrictions: extra direction -> original, forward
    /// overrides, reverse arrivals, and copies indexed by original direction.
    pub via_states: &'static [u32],
    pub via_turns: &'static [[u32; 3]],
    pub via_back: &'static [[u32; 2]],
    pub via_clones: &'static [[u32; 2]],
    /// Per direction: the bearing leaving its start and arriving at its end,
    /// in hundredths of a degree (0 north, 9000 east), judged over 10 m.
    pub de_bearing: &'static [[u16; 2]],
    pub ways: &'static [WayInfo],
    /// Dense extended way flags (32 spare bits per way in v4; all zero for now).
    pub way_flags: &'static [u32],
    /// Explicit ferry durations and whole-way lengths, sorted by `way`.
    pub ferries: &'static [FerryInfo],
    /// Dense way_sides section, one u8 per way in final graph order.
    /// Bits 0-1: left, 2-3: right, relative to the way as drawn in OSM.
    /// Each side: 0 unknown, 1 attached, 2 absent/separate, 3 reserved.
    /// Bits 4-7 are zero; any set makes the whole byte unknown to this reader.
    pub way_sides: &'static [u8],
    pub facility_facts: &'static [FacilityFacts],
    pub riding_speeds: &'static [RidingSpeed],
    /// Whole ordinary stretches split only to connect a private service road.
    pub street_context: &'static [[u32; 3]],
    /// A bit per stretch present in `street_context`, built lazily on first lookup
    /// so non-split stretches skip the binary search in O(1).
    #[doc(hidden)]
    pub street_context_bits: OnceLock<Vec<u32>>,
    pub context_geom: &'static [[i32; 2]],
    pub str_offsets: &'static [u32],
    pub str_bytes: &'static [u8],
    /// What the graph was built from, as JSON: format, built_at, OSM data as of, elevation.
    pub meta: &'static [u8],
    /// The snapping index (`snap::build_index`), as the file keeps it; empty
    /// for a graph built in memory, which works it out when asked.
    pub snap: &'static [u8],
    /// Each stretch's map areas (`AREA_BUSY`, `AREA_PARK`, `AREA_VIBRANT`,
    /// `AREA_VIBRANT_EXPLORE`, and the sight grade `AREA_SIGHT`), from the
    /// `.areas` file beside the graph; empty when there's none.
    pub edge_area: &'static [u8],
    /// Unnamed paths' streets, by stretch (sorted), from the same file.
    pub path_names: &'static [PathName],
    pub parks: Option<Arc<crate::parks::Parks>>,
    /// The sights worth a detour (detourScore 4 or more) the areas file was
    /// made with; empty without them.
    pub sights: &'static [Sight],

    /// Per-graph caches for `cost::nearby_signals` and `cost::nearby_stops`
    /// (eliminates process-global raw-pointer caches and cross-region stalls).
    #[doc(hidden)]
    pub default_nearby_signals: OnceLock<Arc<Vec<u32>>>,
    #[doc(hidden)]
    pub custom_nearby_signals: Mutex<Vec<(u32, Arc<Vec<u32>>)>>,
    #[doc(hidden)]
    pub default_nearby_stops: OnceLock<NearbyStops>,
    #[doc(hidden)]
    pub custom_nearby_stops: Mutex<Vec<(u32, NearbyStops)>>,
}

impl Clone for Graph {
    fn clone(&self) -> Self {
        Self {
            graph_id: self.graph_id,
            car_ways: self.car_ways,
            car_signs: self.car_signs,
            car_exits: self.car_exits,
            car_exit_index: OnceLock::new(),
            car_turn_bans: self.car_turn_bans,
            car_via_states: self.car_via_states,
            car_via_turns: self.car_via_turns,
            car_via_back: self.car_via_back,
            car_via_clones: self.car_via_clones,
            car_ends: self.car_ends,
            car_islands: self.car_islands,
            rider_ways: self.rider_ways,
            bike_ends: self.bike_ends,
            foot_ends: self.foot_ends,
            rider_end_bits: self.rider_end_bits,
            rider_islands: self.rider_islands,
            rider_area_bits: OnceLock::new(),
            car_roads: self.car_roads,
            coverage: self.coverage,
            coverage_bbox: self.coverage_bbox,
            area: self.area,
            cross_streets: self.cross_streets,
            cross_bridges: self.cross_bridges,
            cross_lights: self.cross_lights,
            cross_stops: self.cross_stops,
            near_signals: self.near_signals,
            node_coord: self.node_coord,
            node_flags: self.node_flags,
            node_osm: self.node_osm,
            edge_from: self.edge_from,
            edge_to: self.edge_to,
            edge_way: self.edge_way,
            edge_len: self.edge_len,
            edge_geom: self.edge_geom,
            geom: self.geom,
            edge_climb: self.edge_climb,
            geom_ele: self.geom_ele,
            first_out: self.first_out,
            arc_de: self.arc_de,
            turn_bans: self.turn_bans,
            via_states: self.via_states,
            via_turns: self.via_turns,
            via_back: self.via_back,
            via_clones: self.via_clones,
            de_bearing: self.de_bearing,
            ways: self.ways,
            way_flags: self.way_flags,
            ferries: self.ferries,
            way_sides: self.way_sides,
            facility_facts: self.facility_facts,
            riding_speeds: self.riding_speeds,
            street_context: self.street_context,
            street_context_bits: OnceLock::new(),
            context_geom: self.context_geom,
            str_offsets: self.str_offsets,
            str_bytes: self.str_bytes,
            meta: self.meta,
            snap: self.snap,
            edge_area: self.edge_area,
            path_names: self.path_names,
            parks: self.parks.clone(),
            sights: self.sights,
            default_nearby_signals: OnceLock::new(),
            custom_nearby_signals: Mutex::new(Vec::new()),
            default_nearby_stops: OnceLock::new(),
            custom_nearby_stops: Mutex::new(Vec::new()),
        }
    }
}

/// What an unnamed path is to the streets around it: the street it runs beside
/// and for how far, and the street it crosses. Name ids are 0 for none.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug)]
pub struct PathName {
    pub edge: u32,
    pub beside: u32,
    /// Decimetres of the stretch beside that street.
    pub beside_dm: u32,
    pub crosses: u32,
}

/// On a busy street, or beside one (its sidewalk).
pub const AREA_BUSY: u8 = 1;
/// In a park, garden, cemetery or nature reserve.
pub const AREA_PARK: u8 = 2;
/// On a vibrant block: shops, cafés, restaurants and the like.
pub const AREA_VIBRANT: u8 = 4;
/// Bit 6: on a vibrant block as Explore counts them (from independent places
/// when supplied, otherwise the extract's count).
pub const AREA_VIBRANT_EXPLORE: u8 = 64;
/// Bits 3-5: the best sight within `SIGHT_REACH_M` of the stretch, graded
/// 1 (detourScore 4) to 7 (10); 0 for none.
pub const AREA_SIGHT_SHIFT: u8 = 3;
pub const AREA_SIGHT: u8 = 0b0011_1000;
/// The highest sight grade.
pub const SIGHT_GRADES: u8 = 7;
/// A stretch this close to a sight passes it.
pub const SIGHT_REACH_M: f64 = 40.0;
/// The least detourScore a sight needs to be in the areas file.
pub const SIGHT_MIN_SCORE: f32 = 4.0;
/// v4 areas sidecar magic (`.swmap.areas`).
pub const AREAS_MAGIC: &[u8; 8] = b"SWAREA04";
/// v4 areas sidecar format version.
pub const AREAS_FORMAT: u32 = 4;

/// The vibrance count's code in the areas file, a byte a stretch:
/// `round(VIBRANCE_CODE_SCALE * log2(1 + count))`, 0 for none, saturating
/// at 255 (a count of about 250). Steps of about 2% of the count.
pub const VIBRANCE_CODE_SCALE: f64 = 32.0;

/// A vibrance count (vibrant places in a stretch's 3x3 neighbourhood of
/// 100 m cells, smoothed: `map_areas::vibrance`) as its byte.
pub fn vibrance_code(count: f64) -> u8 {
    if count.is_nan() || count <= 0.0 {
        return 0;
    }
    (VIBRANCE_CODE_SCALE * (1.0 + count).log2()).round().min(255.0) as u8
}

/// The count a vibrance byte stands for.
pub fn vibrance_count(code: u8) -> f64 {
    (f64::from(code) / VIBRANCE_CODE_SCALE).exp2() - 1.0
}

/// A stretch's sight grade (0 for none).
#[inline]
pub fn sight_grade(area: u8) -> u8 {
    (area & AREA_SIGHT) >> AREA_SIGHT_SHIFT
}

/// The grade a detourScore gets: 4 is 1, each point more one more, 10 is 7.
pub fn grade_of_score(score: f32) -> u8 {
    if score.is_nan() || score < SIGHT_MIN_SCORE {
        return 0;
    }
    ((score - SIGHT_MIN_SCORE).floor() as u8 + 1).min(SIGHT_GRADES)
}

/// A sight in the areas file: 12 bytes.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq)]
pub struct Sight {
    /// Degrees times 1e7, as the graph's points.
    pub lon: i32,
    pub lat: i32,
    /// detourScore times 10 (40-100).
    pub score10: u8,
    /// `SIGHT_KINDS`' index, 0 for another.
    pub kind: u8,
    pub _pad: [u8; 2],
}

/// The places' sight kinds, by their index in `Sight::kind`. Append only.
pub const SIGHT_KINDS: [&str; 7] = ["other", "art", "history", "nature", "view", "water", "odd"];

impl Sight {
    pub fn new(lon: f64, lat: f64, score: f32, kind: &str) -> Sight {
        Sight {
            lon: (lon * 1e7).round() as i32,
            lat: (lat * 1e7).round() as i32,
            score10: (score * 10.0).round().clamp(0.0, 255.0) as u8,
            kind: SIGHT_KINDS.iter().position(|k| *k == kind).unwrap_or(0) as u8,
            _pad: [0; 2],
        }
    }

    pub fn score(&self) -> f32 {
        f32::from(self.score10) / 10.0
    }

    pub fn kind_name(&self) -> &'static str {
        SIGHT_KINDS.get(self.kind as usize).copied().unwrap_or("other")
    }
}

/// The file beside a graph that holds its stretches' map areas (`.swmap.areas`).
pub fn areas_path(graph: &Path) -> std::path::PathBuf {
    let mut p = graph.as_os_str().to_owned();
    p.push(".areas");
    std::path::PathBuf::from(p)
}

/// Reads the 16-byte `graph_id` content digest from a v4 `.swmap` file without
/// keeping the mapping alive.
pub fn read_graph_id(graph: &Path) -> Result<[u8; 16]> {
    let secs = MappedSections::open(graph, MAGIC)?;
    let bytes = secs.get("graph_id").with_context(|| format!("{} has no graph_id", graph.display()))?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: invalid graph_id length ({})", graph.display(), bytes.len()))
}

/// Writes a graph's map areas and its paths' streets beside it, stamped with the
/// graph's `graph_id`.
pub fn save_areas(graph: &Path, flags: &[u8], names: &[PathName], meta: &serde_json::Value) -> Result<u64> {
    save_areas_with_parks(graph, flags, names, meta, &[])
}

pub fn save_areas_with_parks(graph: &Path, flags: &[u8], names: &[PathName], meta: &serde_json::Value, parks: &[crate::parks::Park]) -> Result<u64> {
    save_areas_with_sights(graph, flags, names, meta, parks, &[])
}

/// Flags with sight grades, path names, parks and sights, without vibrance.
pub fn save_areas_with_sights(
    graph: &Path,
    flags: &[u8],
    names: &[PathName],
    meta: &serde_json::Value,
    parks: &[crate::parks::Park],
    sights: &[Sight],
) -> Result<u64> {
    save_areas_with_vibrance(graph, flags, names, meta, parks, sights, &[])
}

/// The whole v4 areas file: flags with sight grades, path names, parks, sights,
/// optional vibrance bytes, and the graph's 16-byte `graph_id`.
pub fn save_areas_with_vibrance(
    graph: &Path,
    flags: &[u8],
    names: &[PathName],
    meta: &serde_json::Value,
    parks: &[crate::parks::Park],
    sights: &[Sight],
    vibrance: &[u8],
) -> Result<u64> {
    let graph_id = read_graph_id(graph)?;
    save_areas_for(&areas_path(graph), graph_id, flags, names, meta, parks, sights, vibrance)
}

/// Writes an areas file at `out` stamped with an explicit `graph_id`.
#[allow(clippy::too_many_arguments)]
pub fn save_areas_for(
    out: &Path,
    graph_id: [u8; 16],
    flags: &[u8],
    names: &[PathName],
    meta: &serde_json::Value,
    parks: &[crate::parks::Park],
    sights: &[Sight],
    vibrance: &[u8],
) -> Result<u64> {
    let parks = serde_json::to_vec(parks)?;
    let mut meta = meta.clone();
    if !meta.is_object() {
        meta = serde_json::json!({});
    }
    if let Some(m) = meta.as_object_mut() {
        m.insert("format".into(), AREAS_FORMAT.into());
        m.insert("graph_id".into(), sha256::hex(&graph_id).into());
    }
    let meta = serde_json::to_vec(&meta)?;
    let secs: [(&str, &[u8]); 7] = [
        ("graph_id", &graph_id),
        ("edge_area", flags),
        ("path_names", bytemuck::cast_slice(names)),
        ("meta", &meta),
        ("parks", &parks),
        ("sights", bytemuck::cast_slice(sights)),
        ("vibrance", vibrance),
    ];
    sections::write(out, AREAS_MAGIC, &secs)
}

/// Validates `.areas` sidecar invariants before leaking its mapping.
fn validate_areas_sections(secs: &MappedSections, side: &Path, graph_id: &[u8; 16], n_edges: usize, n_str: usize) -> Result<()> {
    let id_bytes = secs.get("graph_id").with_context(|| format!("{} has no graph_id", side.display()))?;
    let areas_id: [u8; 16] = id_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{}: invalid graph_id length ({})", side.display(), id_bytes.len()))?;
    ensure!(
        &areas_id == graph_id,
        "{}: areas graph_id ({}) does not match graph ({}); run `sidewinder areas` again",
        side.display(),
        sha256::hex(&areas_id),
        sha256::hex(graph_id)
    );
    let meta: serde_json::Value = serde_json::from_slice(secs.get("meta").context("areas has no meta")?).context("reading areas meta")?;
    ensure!(
        meta["format"].as_u64() == Some(u64::from(AREAS_FORMAT)),
        "{}: areas format {} isn't {AREAS_FORMAT}",
        side.display(),
        meta["format"]
    );
    if let Some(hex_id) = meta["graph_id"].as_str() {
        ensure!(hex_id == sha256::hex(graph_id), "{}: meta graph_id disagrees with graph", side.display());
    }
    let flags = secs.get("edge_area").context("areas has no edge_area")?;
    ensure!(
        flags.len() == n_edges,
        "{}: edge_area length {} does not match {} stretches",
        side.display(),
        flags.len(),
        n_edges
    );
    if let Some(bytes) = secs.get("path_names")
        && !bytes.is_empty()
    {
        let names: &[PathName] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("path_names: {e:?}"))?;
        if n_edges <= DEEP_VERIFY_EDGE_LIMIT {
            for (i, p) in names.iter().enumerate() {
                ensure!((p.edge as usize) < n_edges, "path_names[{i}].edge {} out of range ({n_edges})", p.edge);
                ensure!(
                    (p.beside as usize) < n_str && (p.crosses as usize) < n_str,
                    "path_names[{i}] string id out of range ({n_str})"
                );
                if i > 0 {
                    ensure!(names[i - 1].edge < p.edge, "path_names not strictly sorted at {i}");
                }
            }
        }
    }
    if let Some(bytes) = secs.get("sights")
        && !bytes.is_empty()
    {
        let _: &[Sight] = bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("sights: {e:?}"))?;
    }
    Ok(())
}

impl Graph {
    /// An empty in-memory graph, for tests and constructors.
    pub fn empty() -> Graph {
        Graph {
            graph_id: [0; 16],
            car_ways: &[],
            car_signs: &[],
            car_exits: &[],
            car_exit_index: OnceLock::new(),
            car_turn_bans: &[],
            car_via_states: &[],
            car_via_turns: &[],
            car_via_back: &[],
            car_via_clones: &[],
            car_ends: &[],
            car_islands: &[],
            rider_ways: &[],
            bike_ends: &[],
            foot_ends: &[],
            rider_end_bits: &[],
            rider_islands: &[],
            rider_area_bits: OnceLock::new(),
            car_roads: true,
            coverage: &[],
            coverage_bbox: &[],
            area: &[],
            cross_streets: &[],
            cross_bridges: &[],
            cross_lights: &[],
            cross_stops: &[],
            near_signals: &[],
            node_coord: &[],
            node_flags: &[],
            node_osm: &[],
            edge_from: &[],
            edge_to: &[],
            edge_way: &[],
            edge_len: &[],
            edge_geom: &[],
            geom: &[],
            edge_climb: &[],
            geom_ele: &[],
            first_out: &[],
            arc_de: &[],
            turn_bans: &[],
            via_states: &[],
            via_turns: &[],
            via_back: &[],
            via_clones: &[],
            de_bearing: &[],
            ways: &[],
            way_flags: &[],
            ferries: &[],
            way_sides: &[],
            facility_facts: &[],
            riding_speeds: &[],
            street_context: &[],
            street_context_bits: OnceLock::new(),
            context_geom: &[],
            str_offsets: &[],
            str_bytes: &[],
            meta: &[],
            snap: &[],
            edge_area: &[],
            path_names: &[],
            parks: None,
            sights: &[],
            default_nearby_signals: OnceLock::new(),
            custom_nearby_signals: Mutex::new(Vec::new()),
            default_nearby_stops: OnceLock::new(),
            custom_nearby_stops: Mutex::new(Vec::new()),
        }
    }

    /// The canonical 32-character lowercase hex string for this graph's `graph_id`.
    pub fn graph_id_hex(&self) -> String {
        sha256::hex(&self.graph_id)
    }

    /// Explicit ferry metadata for a way, when present.
    #[inline]
    pub fn ferry(&self, way: u32) -> Option<&'static FerryInfo> {
        self.ferries.binary_search_by_key(&way, |f| f.way).ok().map(|i| &self.ferries[i])
    }

    /// Extended 32-bit way flags for a way (0 when `way_flags` is empty in synthetic graphs).
    #[inline]
    pub fn way_flag_bits(&self, way: u32) -> u32 {
        self.way_flags.get(way as usize).copied().unwrap_or(0)
    }

    /// Raw longitude extent, in degrees. Above 180, local geometry may cross
    /// the date line.
    pub fn longitude_span(&self) -> f64 {
        if let Some(b) = self.coverage_bbox.first() {
            return (i64::from(b[2]) - i64::from(b[0])) as f64 * 1e-7;
        }
        let (mut lo, mut hi) = (i32::MAX, i32::MIN);
        for p in self.geom.iter().chain(self.node_coord) {
            lo = lo.min(p[0]);
            hi = hi.max(p[0]);
        }
        if lo > hi { 0.0 } else { (i64::from(hi) - i64::from(lo)) as f64 * 1e-7 }
    }

    /// Validates and attaches an `.areas` sidecar to this graph, checking exact
    /// `graph_id` match and every section invariant before keeping the mapping.
    pub fn try_load_areas(&mut self, side: &Path) -> Result<()> {
        let secs = MappedSections::open(side, AREAS_MAGIC)?;
        let n_str = self.str_offsets.len().saturating_sub(1);
        validate_areas_sections(&secs, side, &self.graph_id, self.n_edges(), n_str)?;
        let parks = match secs.get("parks") {
            Some(bytes) if !bytes.is_empty() => {
                let parsed: Vec<crate::parks::Park> = serde_json::from_slice(bytes).context("reading areas parks")?;
                if parsed.is_empty() {
                    None
                } else {
                    Some(Arc::new(crate::parks::Parks::try_new(parsed).context("invalid areas parks")?))
                }
            }
            _ => None,
        };
        // Every check passed; promote the areas mapping once.
        let leaked = secs.into_leaked();
        self.edge_area = leaked["edge_area"];
        self.path_names = leaked.get("path_names").filter(|b| !b.is_empty()).map_or(&[][..], |b| bytemuck::cast_slice(b));
        self.sights = leaked.get("sights").filter(|b| !b.is_empty()).map_or(&[][..], |b| bytemuck::cast_slice(b));
        self.parks = parks;
        Ok(())
    }

    /// The map areas in the file beside the graph, when there's one made for it.
    fn with_areas(mut self, path: &Path) -> Graph {
        let side = areas_path(path);
        if side.exists()
            && let Err(e) = self.try_load_areas(&side)
        {
            eprintln!("{}: {e:#}", side.display());
        }
        self
    }

    /// The already-mapped search, answer, and areas sections on this graph, for
    /// residency reporting without re-opening or double-mapping the files.
    pub fn pinned_sections(&self) -> Vec<&'static [u8]> {
        let mut out: Vec<&'static [u8]> = vec![
            bytemuck::cast_slice(self.node_coord),
            bytemuck::cast_slice(self.node_flags),
            bytemuck::cast_slice(self.first_out),
            bytemuck::cast_slice(self.arc_de),
            bytemuck::cast_slice(self.edge_from),
            bytemuck::cast_slice(self.edge_to),
            bytemuck::cast_slice(self.edge_way),
            bytemuck::cast_slice(self.edge_len),
            bytemuck::cast_slice(self.edge_climb),
            bytemuck::cast_slice(self.de_bearing),
            bytemuck::cast_slice(self.ways),
            bytemuck::cast_slice(self.ferries),
            bytemuck::cast_slice(self.turn_bans),
            bytemuck::cast_slice(self.via_states),
            bytemuck::cast_slice(self.via_turns),
            bytemuck::cast_slice(self.via_back),
            bytemuck::cast_slice(self.via_clones),
            bytemuck::cast_slice(self.near_signals),
            bytemuck::cast_slice(self.cross_stops),
            bytemuck::cast_slice(self.riding_speeds),
            bytemuck::cast_slice(self.facility_facts),
            self.snap,
            bytemuck::cast_slice(self.cross_streets),
            bytemuck::cast_slice(self.str_offsets),
            self.str_bytes,
            bytemuck::cast_slice(self.street_context),
            bytemuck::cast_slice(self.context_geom),
            bytemuck::cast_slice(self.cross_bridges),
            bytemuck::cast_slice(self.cross_lights),
        ];
        if !self.edge_area.is_empty() {
            out.push(self.edge_area);
        }
        if !self.path_names.is_empty() {
            out.push(bytemuck::cast_slice(self.path_names));
        }
        if !self.sights.is_empty() {
            out.push(bytemuck::cast_slice(self.sights));
        }
        out.retain(|s| !s.is_empty());
        out
    }

    /// An unnamed path's streets, if it has any.
    pub fn path_name(&self, e: u32) -> Option<&PathName> {
        self.path_names.binary_search_by_key(&e, |p| p.edge).ok().map(|i| &self.path_names[i])
    }

    #[inline]
    fn context(&self, edge: u32) -> Option<&[u32; 3]> {
        if self.street_context.is_empty() {
            return None;
        }
        if self.street_context.len() > 8 {
            let bits = self.street_context_bits.get_or_init(|| {
                let max_word = self.street_context.iter().map(|c| (c[0] as usize) >> 5).max().unwrap_or(0);
                let words = self.n_edges().div_ceil(32).max(max_word + 1);
                let mut bits = vec![0u32; words];
                for &[e, _, _] in self.street_context {
                    bits[(e as usize) >> 5] |= 1u32 << (e & 31);
                }
                bits
            });
            if bits.get((edge as usize) >> 5).is_none_or(|&w| w & (1u32 << (edge & 31)) == 0) {
                return None;
            }
        }
        self.street_context.binary_search_by_key(&edge, |c| c[0]).ok().map(|i| &self.street_context[i])
    }

    /// Keep whole-street measurements when a private entrance splits a street.
    pub fn street_points(&self, edge: usize) -> &[[i32; 2]] {
        self.context(edge as u32)
            .map_or_else(|| self.edge_points(edge), |c| &self.context_geom[c[1] as usize..c[2] as usize])
    }

    /// The street a direction's stretch was split from, if a private entrance split it.
    #[inline]
    pub fn street_context_id(&self, de: u32) -> Option<u32> {
        self.context(de >> 1).map(|c| c[1])
    }

    pub fn same_street_context(&self, a: u32, b: u32) -> bool {
        self.context(a >> 1).zip(self.context(b >> 1)).is_some_and(|(a, b)| a[1] == b[1])
    }

    /// Sidewalks on the OSM way's left and right. Swap the pair when walking
    /// against the way. Missing facts and future encodings stay unknown.
    pub fn way_sides(&self, way: u32) -> (Side, Side) {
        let byte = self.way_sides.get(way as usize).copied().unwrap_or(0);
        if byte & 0xf0 != 0 {
            return (Side::Unknown, Side::Unknown);
        }
        (Side::from_bits(byte), Side::from_bits(byte >> 2))
    }

    /// Facts of the attached facility used in this direction, if mapped.
    #[inline]
    pub fn facility(&self, de: u32) -> Option<&FacilityFacts> {
        if self.facility_facts.is_empty()
            || !matches!(
                self.way_of(de).infra_for(de & 1 == 1),
                crate::kinds::INFRA_PAINT | crate::kinds::INFRA_PROTECTED
            )
        {
            return None;
        }
        let key = (self.edge_way[(de >> 1) as usize], (de & 1) as u8);
        self.facility_facts
            .binary_search_by_key(&key, |s| (s.way, s.against))
            .ok()
            .map(|i| &self.facility_facts[i])
    }

    /// The speed of riding a normally pushed path, before hills.
    pub fn riding_speed(&self, de: u32) -> f32 {
        let way = self.edge_way[(de >> 1) as usize];
        let wi = &self.ways[way as usize];
        let speed = self.riding_speeds.binary_search_by_key(&way, |s| s.way).ok().map(|i| &self.riding_speeds[i]);
        match (speed, de & 1 == 1) {
            (Some(s), true) => s.bwd,
            (Some(s), false) => s.fwd,
            (None, true) => self.facility(de).map_or(wi.bike_speed_bwd, |f| f.speed),
            (None, false) => self.facility(de).map_or(wi.bike_speed_fwd, |f| f.speed),
        }
    }

    /// A stretch's map areas (0 when the graph has none).
    #[inline]
    pub fn area(&self, e: usize) -> u8 {
        self.edge_area.get(e).copied().unwrap_or(0)
    }

    /// What the graph was built from (format, built_at, osm_as_of, elevation...).
    pub fn meta(&self) -> serde_json::Value {
        serde_json::from_slice(self.meta).unwrap_or(serde_json::Value::Null)
    }
    pub fn n_nodes(&self) -> usize {
        self.node_coord.len()
    }
    pub fn n_edges(&self) -> usize {
        self.edge_from.len()
    }
    pub fn head(&self, de: u32) -> u32 {
        let e = (de >> 1) as usize;
        if de & 1 == 0 { self.edge_to[e] } else { self.edge_from[e] }
    }
    pub fn tail(&self, de: u32) -> u32 {
        let e = (de >> 1) as usize;
        if de & 1 == 0 { self.edge_from[e] } else { self.edge_to[e] }
    }
    pub fn out_arcs(&self, v: u32) -> &'static [u32] {
        &self.arc_de[self.first_out[v as usize] as usize..self.first_out[v as usize + 1] as usize]
    }
    pub fn way_of(&self, de: u32) -> &'static WayInfo {
        &self.ways[self.edge_way[(de >> 1) as usize] as usize]
    }
    pub fn coord(&self, v: u32) -> [f64; 2] {
        let c = self.node_coord[v as usize];
        [to_deg(c[0]), to_deg(c[1])]
    }
    pub fn name(&self, id: u32) -> &'static str {
        let (a, b) = (self.str_offsets[id as usize] as usize, self.str_offsets[id as usize + 1] as usize);
        std::str::from_utf8(&self.str_bytes[a..b]).unwrap_or("")
    }
    /// Whether `name(id)` is "": no bytes, or bytes that aren't UTF-8. An
    /// empty name is answered from its offsets alone.
    #[inline]
    pub fn name_is_empty(&self, id: u32) -> bool {
        let (a, b) = (self.str_offsets[id as usize] as usize, self.str_offsets[id as usize + 1] as usize);
        a == b || std::str::from_utf8(&self.str_bytes[a..b]).is_err()
    }
    /// An edge's point elevations in metres (NaN where unknown), from `edge_from` to `edge_to`.
    pub fn edge_ele(&self, e: usize) -> Vec<f32> {
        self.geom_ele[self.edge_geom[e] as usize..self.edge_geom[e + 1] as usize]
            .iter()
            .map(|&z| if z == i16::MIN { f32::NAN } else { z as f32 / 10.0 })
            .collect()
    }
    /// An edge's points, from `edge_from` to `edge_to`.
    pub fn edge_points(&self, e: usize) -> &'static [[i32; 2]] {
        &self.geom[self.edge_geom[e] as usize..self.edge_geom[e + 1] as usize]
    }
    /// A direction's points, in the order travelled (lon, lat degrees).
    pub fn de_points(&self, de: u32) -> Vec<[f64; 2]> {
        let pts = self.edge_points((de >> 1) as usize);
        let mut out: Vec<[f64; 2]> = pts.iter().map(|p| [to_deg(p[0]), to_deg(p[1])]).collect();
        if de & 1 == 1 {
            out.reverse();
        }
        out
    }
    pub fn bearing_out(&self, de: u32) -> f64 {
        self.de_bearing[de as usize][0] as f64 / 100.0
    }
    pub fn bearing_in(&self, de: u32) -> f64 {
        self.de_bearing[de as usize][1] as f64 / 100.0
    }
    /// The climb travelling this direction: (up, down, average slope %, steepest 30 m %).
    pub fn climb(&self, de: u32) -> (f32, f32, f32, f32) {
        let c = &self.edge_climb[(de >> 1) as usize];
        if de & 1 == 0 {
            (c.up, c.down, c.avg_slope, c.max_up_fwd)
        } else {
            (c.down, c.up, -c.avg_slope, c.max_up_bwd)
        }
    }
}

// ---------------------------------------------------------------- the file
/// The v4 graph file format. Bump it when a section changes shape; old files are refused.
pub const FORMAT: u32 = 4;
pub const MAGIC: &[u8; 8] = b"SWMAP004";

/// Every section in a v4 `.swmap` file, in on-disk order.
pub const SECTION_NAMES: &[&str] = &[
    "node_coord",
    "node_flags",
    "node_osm",
    "edge_from",
    "edge_to",
    "edge_way",
    "edge_len",
    "edge_geom",
    "geom",
    "edge_climb",
    "geom_ele",
    "first_out",
    "arc_de",
    "de_bearing",
    "ways",
    "way_flags",
    "ferries",
    "way_sides",
    "str_offsets",
    "str_bytes",
    "meta",
    "turn_bans",
    "facility_facts",
    "riding_speeds",
    "street_context",
    "context_geom",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "car_ways",
    "car_signs",
    "car_exit_points",
    "car_turn_bans",
    "car_via_states",
    "car_via_turns",
    "car_via_back",
    "car_via_clones",
    "rider_ways",
    "snap",
    "coverage",
    "coverage_bbox",
    "area",
    "cross_streets",
    "cross_bridges",
    "cross_lights",
    "cross_stops",
    "near_signals",
    "car_ends",
    "car_islands",
    "bike_ends",
    "foot_ends",
    "rider_end_bits",
    "rider_islands",
    "graph_id",
];

/// The sections every search step reads. `sidewinder pin` keeps them in memory,
/// with the answer's and the map areas, so the first trip in a city doesn't
/// wait on the disks.
pub const SEARCH_SECTIONS: &[&str] = &[
    "node_coord",
    "node_flags",
    "first_out",
    "arc_de",
    "edge_from",
    "edge_to",
    "edge_way",
    "edge_len",
    "edge_climb",
    "de_bearing",
    "ways",
    "ferries",
    "turn_bans",
    "via_states",
    "via_turns",
    "via_back",
    "via_clones",
    "near_signals",
    "cross_stops",
    "riding_speeds",
    "facility_facts",
];

/// The sections snapping and every answer read. `sidewinder pin` keeps them in
/// memory too. The route's line and heights (`geom`, `edge_geom`, `geom_ele`)
/// are read a trip at a time so they page in on demand.
pub const ANSWER_SECTIONS: &[&str] = &[
    "snap",
    "cross_streets",
    "str_offsets",
    "str_bytes",
    "street_context",
    "context_geom",
    "cross_bridges",
    "cross_lights",
];

/// What `sidewinder pin` keeps in memory: a map's search and answer sections and
/// its map areas, mapped, with the names of any the file lacks.
/// Validates `.swmap` and `.areas` (including `graph_id` match) before leaking mappings.
#[allow(clippy::type_complexity)]
pub fn pinned_set(path: &Path) -> Result<(Vec<(String, &'static [u8])>, Vec<&'static str>)> {
    let secs = MappedSections::open(path, MAGIC)?;
    validate_mapped_sections(&secs, true, false).with_context(|| format!("reading {}", path.display()))?;
    let graph_id: [u8; 16] = secs.get("graph_id").and_then(|b| b.try_into().ok()).context("graph has no valid graph_id")?;
    let n_edges = secs.get_pod::<u32>("edge_from")?.len();
    let n_str = secs.get_pod::<u32>("str_offsets")?.len().saturating_sub(1);
    let areas = areas_path(path);
    let area_secs = if areas.exists() {
        let area_secs = MappedSections::open(&areas, AREAS_MAGIC)?;
        validate_areas_sections(&area_secs, &areas, &graph_id, n_edges, n_str)?;
        Some(area_secs)
    } else {
        None
    };

    let found = secs.into_leaked();
    let mut set = Vec::new();
    let mut missing = Vec::new();
    for name in SEARCH_SECTIONS.iter().chain(ANSWER_SECTIONS) {
        match found.get(*name) {
            Some(s) => set.push((name.to_string(), *s)),
            None => missing.push(*name),
        }
    }
    if let Some(area_secs) = area_secs {
        set.extend(
            area_secs
                .into_leaked()
                .into_iter()
                .filter(|(name, _)| !matches!(name.as_str(), "vibrance" | "graph_id")),
        );
    }
    Ok((set, missing))
}

/// Computes the canonical 16-byte SHA-256 content digest for a graph's core
/// topology and routing facts.
pub fn compute_graph_id(g: &Graph) -> [u8; 16] {
    compute_graph_id_from_parts(&core_digest_parts(g))
}

/// Parses a 32-character hexadecimal `graph_id` into 16 raw bytes.
pub fn parse_graph_id_hex(s: &str) -> Option<[u8; 16]> {
    let bytes = s.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = (hex(bytes[i * 2])? << 4) | hex(bytes[i * 2 + 1])?;
    }
    Some(out)
}

fn compute_graph_id_from_parts(parts: &[(&str, &[u8])]) -> [u8; 16] {
    let full = sha256::chunked_digest(b"sidewinder:graph_id:v4\0", parts);
    full[..16].try_into().unwrap()
}

fn core_digest_parts(g: &Graph) -> Vec<(&'static str, &[u8])> {
    vec![
        ("node_coord", bytemuck::cast_slice(g.node_coord)),
        ("node_flags", bytemuck::cast_slice(g.node_flags)),
        ("node_osm", bytemuck::cast_slice(g.node_osm)),
        ("edge_from", bytemuck::cast_slice(g.edge_from)),
        ("edge_to", bytemuck::cast_slice(g.edge_to)),
        ("edge_way", bytemuck::cast_slice(g.edge_way)),
        ("edge_len", bytemuck::cast_slice(g.edge_len)),
        ("edge_climb", bytemuck::cast_slice(g.edge_climb)),
        ("de_bearing", bytemuck::cast_slice(g.de_bearing)),
        ("first_out", bytemuck::cast_slice(g.first_out)),
        ("arc_de", bytemuck::cast_slice(g.arc_de)),
        ("ways", bytemuck::cast_slice(g.ways)),
        ("way_flags", bytemuck::cast_slice(g.way_flags)),
        ("ferries", bytemuck::cast_slice(g.ferries)),
        ("way_sides", g.way_sides),
        ("facility_facts", bytemuck::cast_slice(g.facility_facts)),
        ("riding_speeds", bytemuck::cast_slice(g.riding_speeds)),
        ("turn_bans", bytemuck::cast_slice(g.turn_bans)),
        ("street_context", bytemuck::cast_slice(g.street_context)),
        ("context_geom", bytemuck::cast_slice(g.context_geom)),
        ("via_states", bytemuck::cast_slice(g.via_states)),
        ("via_turns", bytemuck::cast_slice(g.via_turns)),
        ("via_back", bytemuck::cast_slice(g.via_back)),
        ("via_clones", bytemuck::cast_slice(g.via_clones)),
        ("car_ways", bytemuck::cast_slice(g.car_ways)),
        ("car_signs", bytemuck::cast_slice(g.car_signs)),
        ("car_exit_points", bytemuck::cast_slice(g.car_exits)),
        ("car_turn_bans", bytemuck::cast_slice(g.car_turn_bans)),
        ("car_via_states", bytemuck::cast_slice(g.car_via_states)),
        ("car_via_turns", bytemuck::cast_slice(g.car_via_turns)),
        ("car_via_back", bytemuck::cast_slice(g.car_via_back)),
        ("car_via_clones", bytemuck::cast_slice(g.car_via_clones)),
        ("rider_ways", bytemuck::cast_slice(g.rider_ways)),
        ("str_offsets", bytemuck::cast_slice(g.str_offsets)),
        ("str_bytes", g.str_bytes),
        ("meta", g.meta),
    ]
}

fn sections(g: &Graph) -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("node_coord", bytemuck::cast_slice(g.node_coord)),
        ("node_flags", bytemuck::cast_slice(g.node_flags)),
        ("node_osm", bytemuck::cast_slice(g.node_osm)),
        ("edge_from", bytemuck::cast_slice(g.edge_from)),
        ("edge_to", bytemuck::cast_slice(g.edge_to)),
        ("edge_way", bytemuck::cast_slice(g.edge_way)),
        ("edge_len", bytemuck::cast_slice(g.edge_len)),
        ("edge_geom", bytemuck::cast_slice(g.edge_geom)),
        ("geom", bytemuck::cast_slice(g.geom)),
        ("edge_climb", bytemuck::cast_slice(g.edge_climb)),
        ("geom_ele", bytemuck::cast_slice(g.geom_ele)),
        ("first_out", bytemuck::cast_slice(g.first_out)),
        ("arc_de", bytemuck::cast_slice(g.arc_de)),
        ("de_bearing", bytemuck::cast_slice(g.de_bearing)),
        ("ways", bytemuck::cast_slice(g.ways)),
        ("way_flags", bytemuck::cast_slice(g.way_flags)),
        ("ferries", bytemuck::cast_slice(g.ferries)),
        ("way_sides", g.way_sides),
        ("str_offsets", bytemuck::cast_slice(g.str_offsets)),
        ("str_bytes", g.str_bytes),
        ("meta", g.meta),
        ("turn_bans", bytemuck::cast_slice(g.turn_bans)),
        ("facility_facts", bytemuck::cast_slice(g.facility_facts)),
        ("riding_speeds", bytemuck::cast_slice(g.riding_speeds)),
        ("street_context", bytemuck::cast_slice(g.street_context)),
        ("context_geom", bytemuck::cast_slice(g.context_geom)),
        ("via_states", bytemuck::cast_slice(g.via_states)),
        ("via_turns", bytemuck::cast_slice(g.via_turns)),
        ("via_back", bytemuck::cast_slice(g.via_back)),
        ("via_clones", bytemuck::cast_slice(g.via_clones)),
        ("car_ways", bytemuck::cast_slice(g.car_ways)),
        ("car_signs", bytemuck::cast_slice(g.car_signs)),
        ("car_exit_points", bytemuck::cast_slice(g.car_exits)),
        ("car_turn_bans", bytemuck::cast_slice(g.car_turn_bans)),
        ("car_via_states", bytemuck::cast_slice(g.car_via_states)),
        ("car_via_turns", bytemuck::cast_slice(g.car_via_turns)),
        ("car_via_back", bytemuck::cast_slice(g.car_via_back)),
        ("car_via_clones", bytemuck::cast_slice(g.car_via_clones)),
        ("rider_ways", bytemuck::cast_slice(g.rider_ways)),
    ]
}

/// Sizes of each part of the graph, in bytes.
pub fn section_sizes(g: &Graph) -> Vec<(&'static str, usize)> {
    let mut out: Vec<(&'static str, usize)> = sections(g).into_iter().map(|(n, b)| (n, b.len())).collect();
    out.push(("snap", g.snap.len()));
    out.extend(startup_sections(g).into_iter().map(|(n, b)| (n, b.len())));
    out.push(("graph_id", g.graph_id.len()));
    out
}

fn startup_sections(g: &Graph) -> Vec<(&'static str, &'static [u8])> {
    vec![
        ("coverage", bytemuck::cast_slice(g.coverage)),
        ("coverage_bbox", bytemuck::cast_slice(g.coverage_bbox)),
        ("area", bytemuck::cast_slice(g.area)),
        ("cross_streets", bytemuck::cast_slice(g.cross_streets)),
        ("cross_bridges", bytemuck::cast_slice(g.cross_bridges)),
        ("cross_lights", bytemuck::cast_slice(g.cross_lights)),
        ("cross_stops", bytemuck::cast_slice(g.cross_stops)),
        ("near_signals", bytemuck::cast_slice(g.near_signals)),
        ("car_ends", bytemuck::cast_slice(g.car_ends)),
        ("car_islands", bytemuck::cast_slice(g.car_islands)),
        ("bike_ends", bytemuck::cast_slice(g.bike_ends)),
        ("foot_ends", bytemuck::cast_slice(g.foot_ends)),
        ("rider_end_bits", bytemuck::cast_slice(g.rider_end_bits)),
        ("rider_islands", bytemuck::cast_slice(g.rider_islands)),
    ]
}

pub fn save(g: &Graph, path: &Path) -> Result<u64> {
    let mut secs: Vec<(&str, &[u8])> = sections(g).into_iter().map(|(n, b)| (n, b as &[u8])).collect();
    let zero_way_flags = if g.way_flags.len() != g.ways.len() {
        vec![0u32; g.ways.len()]
    } else {
        Vec::new()
    };
    if g.way_flags.len() != g.ways.len() {
        secs.iter_mut().find(|s| s.0 == "way_flags").unwrap().1 = bytemuck::cast_slice(&zero_way_flags);
    }
    let unknown_sides = if g.way_sides.len() != g.ways.len() {
        vec![0u8; g.ways.len()]
    } else {
        Vec::new()
    };
    if g.way_sides.len() != g.ways.len() {
        secs.iter_mut().find(|s| s.0 == "way_sides").unwrap().1 = &unknown_sides;
    }
    let mut meta = g.meta();
    if !meta.is_object() {
        meta = serde_json::json!({});
    }
    meta["format"] = serde_json::json!(FORMAT);
    meta["crossing_grids"] = serde_json::json!(crate::crossings::GRIDS);
    meta["near_signals"] = serde_json::json!({"radius": crate::cost::SIGNAL_RADIUS_M, "rules": crate::cost::SIGNAL_RULES});
    let meta = serde_json::to_vec(&meta)?;
    if let Some(s) = secs.iter_mut().find(|s| s.0 == "meta") {
        s.1 = &meta;
    }
    // Compute canonical graph_id over the exact sections being written.
    let digest_parts: Vec<(&str, &[u8])> = [
        "node_coord",
        "node_flags",
        "node_osm",
        "edge_from",
        "edge_to",
        "edge_way",
        "edge_len",
        "edge_climb",
        "de_bearing",
        "first_out",
        "arc_de",
        "ways",
        "way_flags",
        "ferries",
        "way_sides",
        "facility_facts",
        "riding_speeds",
        "turn_bans",
        "street_context",
        "context_geom",
        "via_states",
        "via_turns",
        "via_back",
        "via_clones",
        "car_ways",
        "car_signs",
        "car_exit_points",
        "car_turn_bans",
        "car_via_states",
        "car_via_turns",
        "car_via_back",
        "car_via_clones",
        "rider_ways",
        "str_offsets",
        "str_bytes",
        "meta",
    ]
    .into_iter()
    .map(|name| (name, secs.iter().find(|s| s.0 == name).unwrap().1))
    .collect();
    let graph_id = compute_graph_id_from_parts(&digest_parts);

    // The snapping index, worked out now when the graph doesn't carry one.
    let index: Vec<u32> = if g.snap.is_empty() { crate::snap::build_index(g) } else { Vec::new() };
    secs.push(("snap", if g.snap.is_empty() { bytemuck::cast_slice(&index) } else { g.snap }));
    let (bbox, rows) = if g.coverage_bbox.is_empty() {
        crate::coverage::cells(g.node_coord)
    } else {
        (g.coverage_bbox[0], g.coverage.to_vec())
    };
    let bounds = [bbox];
    let crossings = crate::crossings::Index::from_graph(g);
    secs.extend([
        ("coverage", bytemuck::cast_slice(&rows)),
        ("coverage_bbox", bytemuck::cast_slice(&bounds)),
        ("area", bytemuck::cast_slice(g.area)),
    ]);
    for (name, list) in ["cross_streets", "cross_bridges", "cross_lights"].into_iter().zip(crossings.lists()) {
        secs.push((name, bytemuck::cast_slice(list)));
    }
    secs.push(("cross_stops", bytemuck::cast_slice(crossings.stops())));
    let signals = crate::cost::signals_within(g, crate::cost::SIGNAL_RADIUS_M);
    secs.push(("near_signals", bytemuck::cast_slice(&signals)));
    secs.push(("car_ends", bytemuck::cast_slice(g.car_ends)));
    secs.push(("car_islands", bytemuck::cast_slice(g.car_islands)));
    secs.push(("bike_ends", bytemuck::cast_slice(g.bike_ends)));
    secs.push(("foot_ends", bytemuck::cast_slice(g.foot_ends)));
    let rider_words = g.n_edges().div_ceil(32) * 2;
    let empty_bits = if g.rider_end_bits.len() != rider_words {
        vec![0u32; rider_words]
    } else {
        Vec::new()
    };
    let empty_islands = if g.rider_islands.len() != rider_words {
        vec![0u32; rider_words]
    } else {
        Vec::new()
    };
    secs.push((
        "rider_end_bits",
        if g.rider_end_bits.len() == rider_words {
            bytemuck::cast_slice(g.rider_end_bits)
        } else {
            bytemuck::cast_slice(&empty_bits)
        },
    ));
    secs.push((
        "rider_islands",
        if g.rider_islands.len() == rider_words {
            bytemuck::cast_slice(g.rider_islands)
        } else {
            bytemuck::cast_slice(&empty_islands)
        },
    ));
    secs.push(("graph_id", &graph_id));
    debug_assert_eq!(secs.iter().map(|s| s.0).collect::<Vec<_>>(), SECTION_NAMES);

    let header_len = 16 + secs.len() * 32;
    let align = |x: usize| (x + 63) & !63;
    let mut offset = align(header_len);
    let mut table = Vec::new();
    for (name, bytes) in &secs {
        table.push((*name, offset, bytes.len()));
        offset = align(offset + bytes.len());
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    f.write_all(MAGIC)?;
    f.write_all(&(secs.len() as u64).to_le_bytes())?;
    for (name, off, len) in &table {
        let mut n = [0u8; 16];
        n[..name.len()].copy_from_slice(name.as_bytes());
        f.write_all(&n)?;
        f.write_all(&(*off as u64).to_le_bytes())?;
        f.write_all(&(*len as u64).to_le_bytes())?;
    }
    let mut at = header_len;
    for ((_, bytes), (_, off, _)) in secs.iter().zip(&table) {
        f.write_all(&vec![0u8; off - at])?;
        f.write_all(bytes)?;
        at = off + bytes.len();
    }
    f.flush()?;
    Ok(at as u64)
}

/// Maximum stretch count for automatic full O(N) element-by-element validation
/// during `graph::load`. Larger regional/continental maps validate headers,
/// alignments, section lengths, boundary offsets, coverage, and snap headers in
/// O(1) so mmap startup stays lazy; call `load_verified` for full O(N) checks.
const DEEP_VERIFY_EDGE_LIMIT: usize = 1_000_000;

/// Opens, memory-maps, validates, and loads a v4 `.swmap` graph and its
/// optional `.areas` sidecar. Failed loads never leak `Mmap`.
pub fn load(path: &Path) -> Result<Graph> {
    load_inner(path, false)
}

/// Like `load`, but always runs full O(N) element-by-element cross-section
/// verification regardless of graph size (faulting cold pages from disk).
pub fn load_verified(path: &Path) -> Result<Graph> {
    load_inner(path, true)
}

fn load_inner(path: &Path, force_deep: bool) -> Result<Graph> {
    let secs = MappedSections::open(path, MAGIC)?;
    validate_mapped_sections(&secs, true, force_deep).with_context(|| format!("reading {}", path.display()))?;
    let found = secs.into_leaked();
    let g = build_from_map(&found, true).with_context(|| format!("reading {}", path.display()))?;
    Ok(g.with_areas(path))
}

/// Read sections from a permanent mapping (as `load` does), without sidecars.
pub fn from_bytes(bytes: &'static [u8]) -> Result<Graph> {
    from_bytes_inner(bytes, true)
}

/// Read sections from a partially-built graph mapping during streaming build
/// passes (before startup sections and `graph_id` are finalized).
#[doc(hidden)]
pub fn from_bytes_partial(bytes: &'static [u8]) -> Result<Graph> {
    from_bytes_inner(bytes, false)
}

fn from_bytes_inner(bytes: &'static [u8], require_complete: bool) -> Result<Graph> {
    if bytes.len() < 8 {
        bail!("not a Sidewinder v4 graph");
    }
    if &bytes[..8] != MAGIC {
        bail!(
            "unsupported Sidewinder graph header ({}); rebuild it with this version (expected {})",
            String::from_utf8_lossy(&bytes[..8]),
            String::from_utf8_lossy(MAGIC)
        );
    }
    let table = sections::parse_table(bytes, MAGIC)?;
    let found: HashMap<String, &'static [u8]> = table.into_iter().map(|(n, r)| (n, &bytes[r])).collect();
    validate_found(&found, require_complete)?;
    build_from_map(&found, require_complete)
}

fn try_cast<'a, T: Pod>(bytes: &'a [u8], name: &str) -> Result<&'a [T]> {
    if bytes.is_empty() {
        return Ok(&[]);
    }
    bytemuck::try_cast_slice(bytes).map_err(|e| anyhow::anyhow!("section {name}: {e:?}"))
}

fn req<'a>(get: &impl Fn(&str) -> Option<&'a [u8]>, name: &str) -> Result<&'a [u8]> {
    get(name).with_context(|| format!("graph has no {name}"))
}

fn opt_cast<'a, T: Pod>(get: &impl Fn(&str) -> Option<&'a [u8]>, name: &str) -> Result<&'a [T]> {
    match get(name) {
        Some(b) => try_cast(b, name),
        None => Ok(&[]),
    }
}

fn validate_mapped_sections(secs: &MappedSections, require_complete: bool, force_deep: bool) -> Result<()> {
    validate_sections(&|name| secs.get(name), require_complete, force_deep)
}

fn validate_found(found: &HashMap<String, &[u8]>, require_complete: bool) -> Result<()> {
    validate_sections(&|name| found.get(name).copied(), require_complete, false)
}

/// Cross-section invariant validation on borrowed bytes (runs before any
/// mapping is leaked, so corrupt files return `Err` cleanly with zero leak).
/// Always validates O(1) structural invariants (section alignment, lengths, CSR
/// endpoints, coverage rows, and snap header); runs full O(N) element scans when
/// `force_deep` is set or `n_edges <= DEEP_VERIFY_EDGE_LIMIT`.
fn validate_sections<'a>(get: &impl Fn(&str) -> Option<&'a [u8]>, require_complete: bool, force_deep: bool) -> Result<()> {
    let node_coord: &[[i32; 2]] = try_cast(req(get, "node_coord")?, "node_coord")?;
    let node_flags: &[u32] = try_cast(req(get, "node_flags")?, "node_flags")?;
    let node_osm: &[i64] = try_cast(req(get, "node_osm")?, "node_osm")?;
    let edge_from: &[u32] = try_cast(req(get, "edge_from")?, "edge_from")?;
    let edge_to: &[u32] = try_cast(req(get, "edge_to")?, "edge_to")?;
    let edge_way: &[u32] = try_cast(req(get, "edge_way")?, "edge_way")?;
    let edge_len: &[f32] = try_cast(req(get, "edge_len")?, "edge_len")?;
    let edge_geom: &[u32] = try_cast(req(get, "edge_geom")?, "edge_geom")?;
    let geom: &[[i32; 2]] = try_cast(req(get, "geom")?, "geom")?;
    let edge_climb: &[Climb] = try_cast(req(get, "edge_climb")?, "edge_climb")?;
    let geom_ele: &[i16] = try_cast(req(get, "geom_ele")?, "geom_ele")?;
    let first_out: &[u32] = try_cast(req(get, "first_out")?, "first_out")?;
    let arc_de: &[u32] = try_cast(req(get, "arc_de")?, "arc_de")?;
    let de_bearing: &[[u16; 2]] = try_cast(req(get, "de_bearing")?, "de_bearing")?;
    let ways: &[WayInfo] = try_cast(req(get, "ways")?, "ways")?;
    let way_flags: &[u32] = opt_cast(get, "way_flags")?;
    let ferries: &[FerryInfo] = opt_cast(get, "ferries")?;
    let way_sides: &[u8] = get("way_sides").unwrap_or(&[]);
    let str_offsets: &[u32] = try_cast(req(get, "str_offsets")?, "str_offsets")?;
    let str_bytes: &[u8] = req(get, "str_bytes")?;
    let _meta: &[u8] = req(get, "meta")?;

    let turn_bans: &[[u32; 2]] = opt_cast(get, "turn_bans")?;
    let facility_facts: &[FacilityFacts] = opt_cast(get, "facility_facts")?;
    let riding_speeds: &[RidingSpeed] = opt_cast(get, "riding_speeds")?;
    let street_context: &[[u32; 3]] = opt_cast(get, "street_context")?;
    let context_geom: &[[i32; 2]] = opt_cast(get, "context_geom")?;
    let via_states: &[u32] = opt_cast(get, "via_states")?;
    let via_turns: &[[u32; 3]] = opt_cast(get, "via_turns")?;
    let via_back: &[[u32; 2]] = opt_cast(get, "via_back")?;
    let via_clones: &[[u32; 2]] = opt_cast(get, "via_clones")?;
    let car_ways: &[crate::car::CarWay] = opt_cast(get, "car_ways")?;
    let car_signs: &[crate::car::CarSign] = opt_cast(get, "car_signs")?;
    let car_exits: &[crate::car::CarExit] = opt_cast(get, "car_exit_points")?;
    let car_turn_bans: &[[u32; 2]] = opt_cast(get, "car_turn_bans")?;
    let car_via_states: &[u32] = opt_cast(get, "car_via_states")?;
    let car_via_turns: &[[u32; 3]] = opt_cast(get, "car_via_turns")?;
    let car_via_back: &[[u32; 2]] = opt_cast(get, "car_via_back")?;
    let car_via_clones: &[[u32; 2]] = opt_cast(get, "car_via_clones")?;
    let rider_ways: &[crate::rider_ends::RiderWay] = opt_cast(get, "rider_ways")?;
    let coverage: &[[i32; 3]] = opt_cast(get, "coverage")?;
    let _coverage_bbox: &[[i32; 4]] = opt_cast(get, "coverage_bbox")?;
    let area: &[[i32; 3]] = opt_cast(get, "area")?;
    let cross_streets: &[crate::crossings::Piece] = opt_cast(get, "cross_streets")?;
    let cross_bridges: &[crate::crossings::Piece] = opt_cast(get, "cross_bridges")?;
    let cross_lights: &[crate::crossings::Piece] = opt_cast(get, "cross_lights")?;
    let cross_stops: &[crate::crossings::Piece] = opt_cast(get, "cross_stops")?;
    let _near_signals: &[u32] = opt_cast(get, "near_signals")?;
    let car_ends: &[[u32; 2]] = opt_cast(get, "car_ends")?;
    let _car_islands: &[u32] = opt_cast(get, "car_islands")?;
    let bike_ends: &[[u32; 2]] = opt_cast(get, "bike_ends")?;
    let foot_ends: &[[u32; 2]] = opt_cast(get, "foot_ends")?;
    let rider_end_bits: &[u32] = opt_cast(get, "rider_end_bits")?;
    let rider_islands: &[u32] = opt_cast(get, "rider_islands")?;

    let n_nodes = node_coord.len();
    let n_edges = edge_from.len();
    let n_dirs = n_edges.checked_mul(2).context("edge count overflows direction space")?;
    let n_ways = ways.len();

    ensure!(node_flags.len() == n_nodes, "node_flags length {} != {n_nodes}", node_flags.len());
    ensure!(node_osm.len() == n_nodes, "node_osm length {} != {n_nodes}", node_osm.len());
    ensure!(first_out.len() == n_nodes + 1, "first_out length {} != {}", first_out.len(), n_nodes + 1);
    ensure!(edge_to.len() == n_edges, "edge_to length {} != {n_edges}", edge_to.len());
    ensure!(edge_way.len() == n_edges, "edge_way length {} != {n_edges}", edge_way.len());
    ensure!(edge_len.len() == n_edges, "edge_len length {} != {n_edges}", edge_len.len());
    ensure!(edge_climb.len() == n_edges, "edge_climb length {} != {n_edges}", edge_climb.len());
    ensure!(edge_geom.len() == n_edges + 1, "edge_geom length {} != {}", edge_geom.len(), n_edges + 1);
    ensure!(geom_ele.len() == geom.len(), "geom_ele length {} != {}", geom_ele.len(), geom.len());
    ensure!(arc_de.len() == n_dirs, "arc_de length {} != {n_dirs}", arc_de.len());
    ensure!(de_bearing.len() == n_dirs, "de_bearing length {} != {n_dirs}", de_bearing.len());
    ensure!(
        way_flags.is_empty() || way_flags.len() == n_ways,
        "way_flags length {} != {n_ways}",
        way_flags.len()
    );
    ensure!(
        way_sides.is_empty() || way_sides.len() == n_ways,
        "way_sides length {} != {n_ways}",
        way_sides.len()
    );
    ensure!(
        car_ways.is_empty() || car_ways.len() == n_ways,
        "car_ways length {} != {n_ways}",
        car_ways.len()
    );

    // O(1) boundary, metadata, coverage, and snap header checks (zero bulk page faults).
    ensure!(first_out[0] == 0 && first_out[n_nodes] as usize == n_dirs, "invalid first_out bounds");
    ensure!(edge_geom[0] == 0 && edge_geom[n_edges] as usize == geom.len(), "invalid edge_geom bounds");
    if !str_offsets.is_empty() {
        ensure!(
            str_offsets[0] == 0 && *str_offsets.last().unwrap() as usize == str_bytes.len(),
            "invalid str_offsets bounds"
        );
    } else {
        ensure!(str_bytes.is_empty(), "str_bytes non-empty with empty str_offsets");
    }
    let n_strings = str_offsets.len().saturating_sub(1);
    ensure!(
        n_strings >= 1 || (ways.is_empty() && facility_facts.is_empty() && car_signs.is_empty() && car_exits.is_empty()),
        "string table is empty while string-referencing sections are non-empty"
    );
    validate_coverage_rows(coverage, "coverage")?;
    validate_coverage_rows(area, "area")?;
    if let Some(snap) = get("snap")
        && !snap.is_empty()
    {
        crate::snap::Snapper::validate_bytes(snap, n_edges).context("invalid snap section")?;
    }
    if require_complete {
        let id = req(get, "graph_id")?;
        ensure!(id.len() == 16, "graph_id length {} != 16", id.len());
        let rider_words = n_edges.div_ceil(32) * 2;
        ensure!(
            rider_end_bits.is_empty() || rider_end_bits.len() == rider_words,
            "rider_end_bits length {} != {rider_words}",
            rider_end_bits.len()
        );
        ensure!(
            rider_islands.is_empty() || rider_islands.len() == rider_words,
            "rider_islands length {} != {rider_words}",
            rider_islands.len()
        );
    }

    if !force_deep && n_edges > DEEP_VERIFY_EDGE_LIMIT {
        return Ok(());
    }

    // Full O(N) element-value integrity checks (always run on small graphs and via load_verified).
    ensure!(first_out.windows(2).all(|w| w[0] <= w[1]), "first_out is not monotone");
    ensure!(
        edge_geom.windows(2).all(|w| w[1] >= w[0] && w[1] - w[0] >= 2),
        "edge_geom is not monotone or has edge with fewer than 2 points"
    );
    if !str_offsets.is_empty() {
        ensure!(str_offsets.windows(2).all(|w| w[0] <= w[1]), "str_offsets is not monotone");
    }

    // Edge endpoints, ways, and arcs.
    ensure!(edge_from.iter().all(|&v| (v as usize) < n_nodes), "edge_from out of range");
    ensure!(edge_to.iter().all(|&v| (v as usize) < n_nodes), "edge_to out of range");
    ensure!(edge_way.iter().all(|&w| (w as usize) < n_ways), "edge_way out of range");
    ensure!(arc_de.iter().all(|&d| (d as usize) < n_dirs), "arc_de out of range");
    let mut seen_de = vec![0u64; n_dirs.div_ceil(64)];
    for (v, win) in first_out.windows(2).enumerate() {
        for &de in &arc_de[win[0] as usize..win[1] as usize] {
            let e = (de >> 1) as usize;
            let tail = if de & 1 == 0 { edge_from[e] } else { edge_to[e] };
            ensure!(tail as usize == v, "arc_de {de} at node {v} has tail {tail}");
            let idx = de as usize;
            let word = &mut seen_de[idx >> 6];
            let mask = 1u64 << (idx & 63);
            ensure!(*word & mask == 0, "duplicate arc_de {de}");
            *word |= mask;
        }
    }
    let nonneg_finite = |v: f32| v.is_finite() && v >= 0.0;
    ensure!(edge_len.iter().all(|&l| nonneg_finite(l)), "edge_len must be finite and nonnegative");
    ensure!(
        ways.iter().all(|w| nonneg_finite(w.bike_speed_fwd) && nonneg_finite(w.bike_speed_bwd)),
        "way bike speed must be finite and nonnegative"
    );
    ensure!(
        ways.iter()
            .all(|w| (w.name as usize) < n_strings && (w.ref_ as usize) < n_strings && (w.surface as usize) < n_strings),
        "way string id out of range"
    );

    // Auxiliary way-keyed and edge-keyed tables.
    ensure!(
        ferries
            .iter()
            .all(|f| (f.way as usize) < n_ways && nonneg_finite(f.length_m) && (f.duration_s.is_nan() || nonneg_finite(f.duration_s))),
        "ferries entry out of range or invalid"
    );
    ensure!(ferries.windows(2).all(|w| w[0].way < w[1].way), "ferries not strictly sorted");
    ensure!(
        facility_facts
            .iter()
            .all(|f| (f.way as usize) < n_ways && (f.surface as usize) < n_strings && nonneg_finite(f.speed)),
        "facility_facts index or speed invalid"
    );
    ensure!(
        facility_facts.windows(2).all(|w| (w[0].way, w[0].against) < (w[1].way, w[1].against)),
        "facility_facts not strictly sorted"
    );
    ensure!(
        riding_speeds
            .iter()
            .all(|r| (r.way as usize) < n_ways && nonneg_finite(r.fwd) && nonneg_finite(r.bwd)),
        "riding_speeds way or speed invalid"
    );
    ensure!(riding_speeds.windows(2).all(|w| w[0].way < w[1].way), "riding_speeds not strictly sorted");
    ensure!(rider_ways.iter().all(|r| (r.way as usize) < n_ways), "rider_ways way out of range");
    ensure!(rider_ways.windows(2).all(|w| w[0].way < w[1].way), "rider_ways not strictly sorted");
    ensure!(
        car_signs.iter().all(|s| {
            (s.way as usize) < n_ways
                && (s.destination as usize) < n_strings
                && (s.destination_ref as usize) < n_strings
                && (s.junction_ref as usize) < n_strings
        }),
        "car_signs index out of range"
    );
    ensure!(car_signs.windows(2).all(|w| w[0].way < w[1].way), "car_signs not strictly sorted");
    ensure!(
        car_exits.iter().all(|e| {
            (e.ref_ as usize) < n_strings
                && (e.name as usize) < n_strings
                && if e.point == NONE {
                    (e.location as usize) < n_nodes
                } else {
                    let loc = e.location as usize;
                    loc < n_edges && (e.point as usize) < (edge_geom[loc + 1] - edge_geom[loc]) as usize
                }
        }),
        "car_exits index out of range"
    );
    ensure!(car_exits.windows(2).all(|w| w[0].node < w[1].node), "car_exits not strictly sorted");
    validate_turn_bans(turn_bans, n_dirs, "turn_bans")?;
    validate_turn_bans(car_turn_bans, n_dirs, "car_turn_bans")?;
    validate_via_tables(via_states, via_turns, via_back, via_clones, n_dirs, "")?;
    validate_via_tables(car_via_states, car_via_turns, car_via_back, car_via_clones, n_dirs, "car_")?;
    ensure!(
        street_context
            .iter()
            .all(|c| (c[0] as usize) < n_edges && c[1] <= c[2] && c[2] - c[1] >= 2 && (c[2] as usize) <= context_geom.len()),
        "street_context out of range"
    );
    ensure!(street_context.windows(2).all(|w| w[0][0] < w[1][0]), "street_context not strictly sorted");
    validate_edge_pieces(cross_streets, n_edges, edge_geom, "cross_streets")?;
    validate_edge_pieces(cross_bridges, n_edges, edge_geom, "cross_bridges")?;
    validate_node_pieces(cross_lights, n_nodes, "cross_lights")?;
    validate_node_pieces(cross_stops, n_nodes, "cross_stops")?;
    ensure!(car_ends.iter().all(|r| (r[0] as usize) < n_edges), "car_ends edge out of range");
    ensure!(car_ends.windows(2).all(|w| w[0][0] < w[1][0]), "car_ends not strictly sorted");
    ensure!(bike_ends.iter().all(|r| (r[0] as usize) < n_edges), "bike_ends edge out of range");
    ensure!(bike_ends.windows(2).all(|w| w[0][0] < w[1][0]), "bike_ends not strictly sorted");
    ensure!(foot_ends.iter().all(|r| (r[0] as usize) < n_edges), "foot_ends edge out of range");
    ensure!(foot_ends.windows(2).all(|w| w[0][0] < w[1][0]), "foot_ends not strictly sorted");

    Ok(())
}

fn validate_coverage_rows(rows: &[[i32; 3]], label: &str) -> Result<()> {
    ensure!(
        rows.iter().all(|r| r[1] <= r[2] && r[0] < i32::MAX && r[2] < i32::MAX),
        "{label} row bounds invalid"
    );
    ensure!(
        rows.windows(2).all(|w| w[0][0] < w[1][0] || (w[0][0] == w[1][0] && w[0][2] < w[1][1])),
        "{label} rows not sorted and non-overlapping"
    );
    Ok(())
}

fn validate_turn_bans(bans: &[[u32; 2]], n_dirs: usize, label: &str) -> Result<()> {
    ensure!(
        bans.iter().all(|b| (b[0] as usize) < n_dirs && (b[1] as usize) < n_dirs),
        "{label} direction out of range"
    );
    ensure!(bans.windows(2).all(|w| w[0] <= w[1]), "{label} not sorted");
    Ok(())
}

fn validate_via_tables(states: &[u32], turns: &[[u32; 3]], back: &[[u32; 2]], clones: &[[u32; 2]], n_dirs: usize, prefix: &str) -> Result<()> {
    ensure!(states.iter().all(|&d| (d as usize) < n_dirs), "{prefix}via_states direction out of range");
    let n_states = n_dirs.checked_add(states.len()).context("via state count overflows")?;
    ensure!(n_states <= NONE as usize, "via state count overflows NONE sentinel");
    ensure!(
        turns
            .iter()
            .all(|r| (r[0] as usize) < n_states && (r[1] as usize) < n_dirs && (r[2] == NONE || (r[2] as usize) < n_states)),
        "{prefix}via_turns state out of range"
    );
    ensure!(turns.windows(2).all(|w| w[0] <= w[1]), "{prefix}via_turns not sorted");
    ensure!(
        back.iter().all(|r| (r[0] as usize) < n_states && (r[1] as usize) < n_states),
        "{prefix}via_back state out of range"
    );
    ensure!(back.windows(2).all(|w| w[0] <= w[1]), "{prefix}via_back not sorted");
    ensure!(
        clones.iter().all(|r| (r[0] as usize) < n_dirs && (r[1] as usize) < n_states),
        "{prefix}via_clones state out of range"
    );
    ensure!(clones.windows(2).all(|w| w[0] <= w[1]), "{prefix}via_clones not sorted");
    Ok(())
}

fn validate_node_pieces(pieces: &[crate::crossings::Piece], n_nodes: usize, label: &str) -> Result<()> {
    ensure!(pieces.iter().all(|p| (p.owner as usize) < n_nodes), "{label} node out of range");
    ensure!(pieces.windows(2).all(|w| w[0].key <= w[1].key), "{label} not sorted by key");
    Ok(())
}

fn validate_edge_pieces(pieces: &[crate::crossings::Piece], n_edges: usize, edge_geom: &[u32], label: &str) -> Result<()> {
    ensure!(
        pieces.iter().all(|p| {
            let e = p.owner as usize;
            e < n_edges
                && (p.segment as usize)
                    .checked_add(1)
                    .is_some_and(|next| next < (edge_geom[e + 1] - edge_geom[e]) as usize)
        }),
        "{label} edge/segment out of range"
    );
    ensure!(pieces.windows(2).all(|w| w[0].key <= w[1].key), "{label} not sorted by key");
    Ok(())
}

fn build_from_map(found: &HashMap<String, &'static [u8]>, require_complete: bool) -> Result<Graph> {
    let get = |n: &str| -> Result<&'static [u8]> { found.get(n).copied().with_context(|| format!("graph has no {n}")) };
    let opt = |n: &str| -> &'static [u8] { found.get(n).copied().unwrap_or(&[]) };
    fn cast<T: Pod>(b: &'static [u8], n: &str) -> Result<&'static [T]> {
        if b.is_empty() {
            return Ok(&[]);
        }
        bytemuck::try_cast_slice(b).map_err(|e| anyhow::anyhow!("section {n}: {e:?}"))
    }
    let graph_id: [u8; 16] = if require_complete {
        get("graph_id")?.try_into().context("graph_id must be 16 bytes")?
    } else {
        found.get("graph_id").and_then(|b| (*b).try_into().ok()).unwrap_or([0; 16])
    };
    let ways: &'static [WayInfo] = cast(get("ways")?, "ways")?;
    let way_sides = opt("way_sides");
    Ok(Graph {
        graph_id,
        car_ways: cast(opt("car_ways"), "car_ways")?,
        car_signs: cast(opt("car_signs"), "car_signs")?,
        car_exit_index: OnceLock::new(),
        car_exits: cast(opt("car_exit_points"), "car_exit_points")?,
        car_turn_bans: cast(opt("car_turn_bans"), "car_turn_bans")?,
        car_via_states: cast(opt("car_via_states"), "car_via_states")?,
        car_via_turns: cast(opt("car_via_turns"), "car_via_turns")?,
        car_via_back: cast(opt("car_via_back"), "car_via_back")?,
        car_via_clones: cast(opt("car_via_clones"), "car_via_clones")?,
        car_ends: cast(opt("car_ends"), "car_ends")?,
        car_islands: cast(opt("car_islands"), "car_islands")?,
        rider_ways: cast(opt("rider_ways"), "rider_ways")?,
        bike_ends: cast(opt("bike_ends"), "bike_ends")?,
        foot_ends: cast(opt("foot_ends"), "foot_ends")?,
        rider_end_bits: cast(opt("rider_end_bits"), "rider_end_bits")?,
        rider_islands: cast(opt("rider_islands"), "rider_islands")?,
        rider_area_bits: OnceLock::new(),
        car_roads: true,
        coverage: cast(opt("coverage"), "coverage")?,
        coverage_bbox: cast(opt("coverage_bbox"), "coverage_bbox")?,
        area: cast(opt("area"), "area")?,
        cross_streets: cast(opt("cross_streets"), "cross_streets")?,
        cross_bridges: cast(opt("cross_bridges"), "cross_bridges")?,
        cross_lights: cast(opt("cross_lights"), "cross_lights")?,
        cross_stops: cast(opt("cross_stops"), "cross_stops")?,
        near_signals: cast(opt("near_signals"), "near_signals")?,
        node_coord: cast(get("node_coord")?, "node_coord")?,
        node_flags: cast(get("node_flags")?, "node_flags")?,
        node_osm: cast(get("node_osm")?, "node_osm")?,
        edge_from: cast(get("edge_from")?, "edge_from")?,
        edge_to: cast(get("edge_to")?, "edge_to")?,
        edge_way: cast(get("edge_way")?, "edge_way")?,
        edge_len: cast(get("edge_len")?, "edge_len")?,
        edge_geom: cast(get("edge_geom")?, "edge_geom")?,
        geom: cast(get("geom")?, "geom")?,
        edge_climb: cast(get("edge_climb")?, "edge_climb")?,
        geom_ele: cast(get("geom_ele")?, "geom_ele")?,
        first_out: cast(get("first_out")?, "first_out")?,
        arc_de: cast(get("arc_de")?, "arc_de")?,
        turn_bans: cast(opt("turn_bans"), "turn_bans")?,
        via_states: cast(opt("via_states"), "via_states")?,
        via_turns: cast(opt("via_turns"), "via_turns")?,
        via_back: cast(opt("via_back"), "via_back")?,
        via_clones: cast(opt("via_clones"), "via_clones")?,
        de_bearing: cast(get("de_bearing")?, "de_bearing")?,
        ways,
        way_flags: cast(opt("way_flags"), "way_flags")?,
        ferries: cast(opt("ferries"), "ferries")?,
        way_sides,
        facility_facts: cast(opt("facility_facts"), "facility_facts")?,
        riding_speeds: cast(opt("riding_speeds"), "riding_speeds")?,
        street_context: cast(opt("street_context"), "street_context")?,
        street_context_bits: OnceLock::new(),
        context_geom: cast(opt("context_geom"), "context_geom")?,
        str_offsets: cast(get("str_offsets")?, "str_offsets")?,
        str_bytes: get("str_bytes")?,
        meta: get("meta")?,
        snap: opt("snap"),
        edge_area: &[],
        path_names: &[],
        parks: None,
        sights: &[],
        default_nearby_signals: OnceLock::new(),
        custom_nearby_signals: Mutex::new(Vec::new()),
        default_nearby_stops: OnceLock::new(),
        custom_nearby_stops: Mutex::new(Vec::new()),
    })
}

/// Seconds since 1970 as "2026-10-12T20:21:02Z".
pub fn iso8601(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dates() {
        assert_eq!(super::iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(super::iso8601(1_791_850_000), "2026-10-13T00:06:40Z");
        assert_eq!(super::iso8601(951_782_400), "2000-02-29T00:00:00Z", "a leap day");
        assert_eq!(super::iso8601(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(super::iso8601(4_102_444_800), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn street_context_bitset_matches_linear_scan() {
        // Use > 8 entries so the lazy `street_context_bits` path activates, covering
        // u32 word boundaries (0, 31, 32, 63, 64, 95, 96).
        let mut g = super::Graph::empty();
        g.edge_from = Box::leak(vec![0u32; 120].into_boxed_slice());
        g.edge_len = Box::leak(vec![10.0f32; 120].into_boxed_slice());
        let entries: Vec<[u32; 3]> = [0u32, 1, 15, 31, 32, 33, 63, 64, 95, 96, 119]
            .into_iter()
            .enumerate()
            .map(|(i, e)| [e, (i as u32 / 2) * 10, (i as u32 / 2) * 10 + 2])
            .collect();
        g.street_context = Box::leak(entries.clone().into_boxed_slice());
        for e in 0..120u32 {
            let expected = entries.iter().find(|c| c[0] == e).map(|c| c[1]);
            assert_eq!(g.street_context_id(e * 2), expected, "edge {e} fwd");
            assert_eq!(g.street_context_id(e * 2 + 1), expected, "edge {e} bwd");
        }
        assert!(g.same_street_context(0, 2));
        assert!(!g.same_street_context(0, 4));
        assert!(!g.same_street_context(0, 30));
        assert!(g.street_context_bits.get().is_some());
    }

    #[test]
    fn street_context_bitset_handles_empty_edge_from() {
        let mut g = super::Graph::empty();
        let entries: Vec<[u32; 3]> = [0u32, 3, 17, 31, 32, 48, 63, 64, 95, 96, 128]
            .into_iter()
            .enumerate()
            .map(|(i, e)| [e, i as u32 * 10, i as u32 * 10 + 2])
            .collect();
        g.street_context = Box::leak(entries.clone().into_boxed_slice());
        assert_eq!(g.n_edges(), 0);
        for &[e, id, _] in &entries {
            assert_eq!(g.street_context_id(e * 2), Some(id));
        }
        assert_eq!(g.street_context_id(2 * 2), None);
        assert_eq!(g.street_context_id(200 * 2), None);
    }
}
