//! The routing graph: junctions, the stretches of way between them, and what
//! each stretch is.
//!
//! Everything is a flat array of plain numbers, written to one file and read
//! back by memory-mapping it: loading is instant, and a server holds only the
//! pages its routes touch. A stretch ("edge") runs between two junctions
//! ("nodes") and can be travelled both ways: direction `de = edge * 2` goes
//! from `edge_from` to `edge_to`, `edge * 2 + 1` back. Whether a bike may go
//! that way is the cost model's business, not the graph's.

pub use crate::geo::{bearing, haversine, point_along, to_deg};
use crate::kinds::{Climb, RoadClass};
use anyhow::{Context, Result, bail};
use bytemuck::{Pod, Zeroable};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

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

/// Alleycat facts, kept in the byte that older graphs left spare.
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
/// one across traffic. Graphs built before 2026-10-15 have none: right-hand.
pub const W3_LEFT_HAND: u8 = 128;

/// Riding speeds only where opening a way changes its ordinary bike speed.
/// An optional, sorted section: old graphs and other profiles do not need it.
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
    /// GraphHopper's bike_priority (1.0 neutral).
    pub bike_priority: f32,
    /// GraphHopper's bike_average_speed each way (km/h, before hills).
    /// For a ferry, `bike_speed_fwd` is its tagged duration in seconds (NaN
    /// without one), and `bike_speed_bwd`, when negative, is minus the whole
    /// ferry way's length in metres, so each piece of a split ferry takes the
    /// whole way's speed (maps built before 0.13.0 hold the duration here too).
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
    /// Bike infrastructure (tags::INFRA_*).
    pub infra: u8,
    /// How busy it is: tags::QUIET, MODERATE, BUSY.
    pub level: u8,
    /// mtb:scale + 1, sac_scale rank (0 when missing).
    pub mtb: u8,
    pub sac: u8,
    pub smoothness: u8,
    /// Which ways along the way someone on foot may go: FOOT_FWD, FOOT_BWD
    /// (GraphHopper's foot access).
    pub foot: u8,
    /// GraphHopper's foot_priority, as its code (10 neutral), for the way off
    /// any walking route; on one, it counts as 10.
    pub foot_priority: u8,
    /// Width in decimetres (maxwidth, maxwidth:physical or width), NO_WIDTH when not tagged.
    pub max_width: u8,
    /// Alleycat permissions; zero in older graphs.
    pub flags3: u8,
}

pub const FOOT_FWD: u8 = 1;
pub const FOOT_BWD: u8 = 2;
/// No width tagged, or 12.7 m or more: GraphHopper's max_width reads it as infinite.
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
    /// Closed trunks keep their role on maps already in service; other arms
    /// unavailable to a particular model (including private roads) still count.
    pub fn is_car_only_non_trunk(&self) -> bool {
        self.rc() != RoadClass::Trunk && !self.has(W_BIKE | W_FOOT) && self.has3(W3_CLOSED)
    }
    /// Posted speed in the direction of travel (None when not posted).
    pub fn maxspeed(&self, backward: bool) -> Option<f32> {
        let v = if backward { self.maxspeed_bwd } else { self.maxspeed_fwd };
        (!v.is_nan()).then_some(v)
    }
}

pub struct Graph {
    pub car_ways: &'static [crate::car::CarWay],
    pub car_signs: &'static [crate::car::CarSign],
    pub car_exits: &'static [crate::car::CarExit],
    /// Geometry exits indexed by stretch, initialized on the first departure.
    pub car_exit_index: &'static std::sync::OnceLock<Vec<usize>>,
    pub car_turn_bans: &'static [[u32; 2]],
    pub car_via_states: &'static [u32],
    pub car_via_turns: &'static [[u32; 3]],
    pub car_via_back: &'static [[u32; 2]],
    pub car_via_clones: &'static [[u32; 2]],
    pub car_ends: &'static [[u32; 2]],
    pub car_islands: &'static [u32],

    /// Private streets for riders (#92, `rider_ends`): each street's opened
    /// rider facts, sorted by way; the bike's and the walker's ends-only
    /// areas, sparse [stretch, area] sorted by stretch; a bit per stretch
    /// that is ends-only (bikes', then walkers'); and a bit per stretch on an
    /// island of the opened network (bikes', then walkers'). Empty on older maps.
    pub rider_ways: &'static [crate::rider_ends::RiderWay],
    pub bike_ends: &'static [[u32; 2]],
    pub foot_ends: &'static [[u32; 2]],
    pub rider_end_bits: &'static [u32],
    pub rider_islands: &'static [u32],
    /// A bit per stretch in a bike area (`bike_ends`), worked out on first
    /// use: Alleycat's legs price the public streets behind private gates.
    pub rider_area_bits: &'static std::sync::OnceLock<Vec<u32>>,
    /// The map carries the facts above (meta `rider_ends`): every read-time
    /// change for private streets is gated by it. Never an API or landmark field.
    pub rider_ends: bool,

    /// Build capability; absent on maps made before car roads. Never an API or landmark field.
    pub car_roads: bool,
    /// Optional startup indexes, after snap in the file. Coverage bounds are
    /// exact junction bounds in OSM units, one record even for an empty map.
    pub coverage: &'static [[i32; 3]],
    pub coverage_bbox: &'static [[i32; 4]],
    pub area: &'static [[i32; 3]],
    pub cross_streets: &'static [crate::crossings::Piece],
    pub cross_bridges: &'static [crate::crossings::Piece],
    pub cross_lights: &'static [crate::crossings::Piece],
    /// The stop grid (#37), stored since `crossing_grids` 2 (#39).
    pub cross_stops: &'static [crate::crossings::Piece],
    /// A bit per junction: a signal within the radius in the meta's
    /// `near_signals` (#39), as `cost::signals_within` works it out.
    pub near_signals: &'static [u32],
    /// All three grids are present, including legitimately empty grids.
    pub has_crossings: bool,
    pub node_coord: &'static [[i32; 2]],
    pub node_flags: &'static [u16],
    pub node_osm: &'static [i64],
    pub edge_from: &'static [u32],
    pub edge_to: &'static [u32],
    pub edge_way: &'static [u32],
    pub edge_len: &'static [f32],
    pub edge_geom: &'static [u32],
    pub geom: &'static [[i32; 2]],
    pub edge_climb: &'static [Climb],
    /// Elevation at each line point, decimetres (i16::MIN where unknown).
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
    /// Dense way_sides section, one u8 per way in final graph order.
    /// Bits 0-1: left, 2-3: right, relative to the way as drawn in OSM.
    /// Each side: 0 unknown, 1 attached, 2 absent/separate, 3 reserved.
    /// Bits 4-7 are zero; any set makes the whole byte unknown to this reader.
    /// Ways walkers cannot use store 0. Empty on old or wrong-length maps.
    pub way_sides: &'static [u8],
    pub facility_facts: &'static [FacilityFacts],
    pub riding_speeds: &'static [RidingSpeed],
    /// Whole ordinary stretches split only to connect a private service road.
    pub street_context: &'static [[u32; 3]],
    pub context_geom: &'static [[i32; 2]],
    pub str_offsets: &'static [u32],
    pub str_bytes: &'static [u8],
    /// What the graph was built from, as JSON: format, built_at, OSM data as of, elevation.
    pub meta: &'static [u8],
    /// The snapping index (`snap::build_index`), as the file keeps it; empty
    /// for a graph built in memory, which works it out when asked.
    pub snap: &'static [u8],
    /// Each stretch's map areas (AREA_BUSY, AREA_PARK, AREA_VIBRANT,
    /// AREA_VIBRANT_EXPLORE and the sight grade, AREA_SIGHT), from the
    /// file beside the graph (`sidewinder areas`); empty when there's none.
    pub edge_area: &'static [u8],
    /// Unnamed paths' streets, by stretch (sorted), from the same file.
    pub path_names: &'static [PathName],
    pub parks: Option<&'static crate::parks::Parks>,
    /// The sights worth a detour (detourScore 4 or more) the areas file was
    /// made with, from the region's places (#128); empty without them.
    pub sights: &'static [Sight],
    /// The flag Explore and wander read for a vibrant block:
    /// AREA_VIBRANT_EXPLORE in a format 2 areas file, AREA_VIBRANT in an
    /// older one (whose bit 6 is never set).
    pub explore_vibrant: u8,
}

/// What an unnamed path is to the streets around it (a client's
/// sidewalks.py): the street it runs beside and for how far, and the street
/// it crosses. Name ids are 0 for none.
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
/// Bit 6: on a vibrant block as Explore and wander count them (#128): from
/// the region's independent places when the areas were made with them,
/// else the same as AREA_VIBRANT. Format 2 only; other models read
/// AREA_VIBRANT, the extract's count, as before.
pub const AREA_VIBRANT_EXPLORE: u8 = 64;
/// Bits 3-5: the best sight within SIGHT_REACH_M of the stretch, graded
/// 1 (detourScore 4) to 7 (10); 0 for none (#128). Old areas files leave
/// them 0, and older servers read only the three bits above.
pub const AREA_SIGHT_SHIFT: u8 = 3;
pub const AREA_SIGHT: u8 = 0b0011_1000;
/// The highest sight grade.
pub const SIGHT_GRADES: u8 = 7;
/// A stretch this close to a sight passes it.
pub const SIGHT_REACH_M: f64 = 40.0;
/// The least detourScore a sight needs to be in the areas file.
pub const SIGHT_MIN_SCORE: f32 = 4.0;
/// The same magic since the first areas file: sections a reader doesn't
/// know are skipped, so an older server still reads a newer file. The
/// format is in its meta (`format`).
pub const AREAS_MAGIC: &[u8; 8] = b"BYWAYA01";
/// 1: flags, path names, parks. 2: sight grades and Explore's vibrant bit in
/// the flags, and the sights themselves (#128). 3: each stretch's vibrance
/// count (`vibrance`, #151), which the router doesn't read (older servers
/// skip it) and the map's `streets` layer grades.
pub const AREAS_FORMAT: u32 = 3;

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
    // NaN too: no grade.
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

/// The file beside a graph that holds its stretches' map areas.
pub fn areas_path(graph: &Path) -> std::path::PathBuf {
    let mut p = graph.as_os_str().to_owned();
    p.push(".areas");
    std::path::PathBuf::from(p)
}

/// Writes a graph's map areas and its paths' streets beside it, with what they came from.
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

/// The whole file (format 3): flags with sight grades, path names, parks,
/// sights, and each stretch's vibrance byte (`vibrance_code`; empty for none).
pub fn save_areas_with_vibrance(
    graph: &Path,
    flags: &[u8],
    names: &[PathName],
    meta: &serde_json::Value,
    parks: &[crate::parks::Park],
    sights: &[Sight],
    vibrance: &[u8],
) -> Result<u64> {
    let parks = serde_json::to_vec(parks)?;
    let mut meta = meta.clone();
    if let Some(m) = meta.as_object_mut() {
        m.insert("format".into(), AREAS_FORMAT.into());
    }
    let meta = serde_json::to_vec(&meta)?;
    let secs: [(&str, &[u8]); 6] = [
        ("edge_area", flags),
        ("path_names", bytemuck::cast_slice(names)),
        ("meta", &meta),
        ("parks", &parks),
        ("sights", bytemuck::cast_slice(sights)),
        ("vibrance", vibrance),
    ];
    crate::sections::write(&areas_path(graph), AREAS_MAGIC, &secs)
}

impl Graph {
    /// Raw longitude extent, in degrees. Above 180, local geometry may cross
    /// the date line; old sidecars using raw longitude distances need care.
    /// The stored coverage box answers at once: a scan would read every line
    /// in the map. It spans the junctions the map serves.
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

    /// The map areas in the file beside the graph, when there's one made for it.
    fn with_areas(mut self, path: &Path) -> Graph {
        let side = areas_path(path);
        if side.exists() {
            match crate::sections::read(&side, AREAS_MAGIC) {
                Ok(secs) => match secs.get("edge_area") {
                    Some(flags) if flags.len() == self.n_edges() => {
                        self.edge_area = flags;
                        if let Some(bytes) = secs.get("parks") {
                            match serde_json::from_slice::<Vec<crate::parks::Park>>(bytes) {
                                Ok(parks) => self.parks = Some(Box::leak(Box::new(crate::parks::Parks::new(parks)))),
                                Err(e) => eprintln!("{}: park names unavailable: {e}", side.display()),
                            }
                        }
                        self.path_names = secs.get("path_names").map_or(&[][..], |b| bytemuck::cast_slice(b));
                        let format = secs
                            .get("meta")
                            .and_then(|m| serde_json::from_slice::<serde_json::Value>(m).ok())
                            .and_then(|m| m["format"].as_u64())
                            .unwrap_or(1);
                        self.explore_vibrant = if format >= 2 { AREA_VIBRANT_EXPLORE } else { AREA_VIBRANT };
                        // Format 2's sights; an older file has none.
                        self.sights = match secs.get("sights").map(|b| bytemuck::try_cast_slice(b)) {
                            Some(Ok(sights)) => sights,
                            Some(Err(_)) => {
                                eprintln!("{}: sights unreadable, left out", side.display());
                                &[]
                            }
                            None => &[],
                        };
                    }
                    _ => eprintln!("{} doesn't match its graph; run `sidewinder areas` again", side.display()),
                },
                Err(e) => eprintln!("{}: {e}", side.display()),
            }
        }
        self
    }

    /// An unnamed path's streets, if it has any.
    pub fn path_name(&self, e: u32) -> Option<&PathName> {
        self.path_names.binary_search_by_key(&e, |p| p.edge).ok().map(|i| &self.path_names[i])
    }

    fn context(&self, edge: u32) -> Option<&[u32; 3]> {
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
/// The file format. Bump it when a section changes shape; old files are refused.
pub const FORMAT: u32 = 3;
pub const MAGIC: &[u8; 8] = b"BYWAYG03";

/// The sections every search step reads. `sidewinder pin` keeps them in memory,
/// with the answer's and the map areas, so the first trip in a city doesn't
/// wait on the disks (docs/SERVER.md, "Memory"). Add a section here when a
/// search starts reading it.
/// way_sides stays out until a walking price reads it during search; move it
/// here then so pinning covers those reads too.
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

/// The sections snapping and every answer read: a cold trip read these in
/// about 90 places, more than the search's own (crossings and their streets'
/// names most). `sidewinder pin` keeps them in memory too. The route's line and
/// heights (`geom`, `edge_geom`, `geom_ele`) are read a trip at a time, in a
/// few places, so they page in.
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
/// its map areas, mapped, with the names of any the file lacks (an older map
/// works them out at start-up).
#[allow(clippy::type_complexity)]
pub fn pinned_set(path: &Path) -> Result<(Vec<(String, &'static [u8])>, Vec<&'static str>)> {
    let secs = crate::sections::read(path, MAGIC)?;
    let mut set = Vec::new();
    let mut missing = Vec::new();
    for name in SEARCH_SECTIONS.iter().chain(ANSWER_SECTIONS) {
        match secs.get(*name) {
            Some(s) => set.push((name.to_string(), *s)),
            None => missing.push(*name),
        }
    }
    let areas = areas_path(path);
    if areas.exists() {
        // Not the vibrance bytes: only the map's layers read them (#151).
        set.extend(crate::sections::read(&areas, AREAS_MAGIC)?.into_iter().filter(|(name, _)| name != "vibrance"));
    }
    Ok((set, missing))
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
    // Saving an old or in-memory graph still writes a dense unknown section.
    let unknown = if g.way_sides.len() != g.ways.len() {
        vec![0; g.ways.len()]
    } else {
        Vec::new()
    };
    if g.way_sides.len() != g.ways.len() {
        secs.iter_mut().find(|s| s.0 == "way_sides").unwrap().1 = &unknown;
    }
    // The crossing grids written below follow this build's rules: say so.
    let mut meta = g.meta();
    if !meta.is_object() {
        meta = serde_json::json!({});
    }
    if g.car_roads {
        meta["car_roads"] = serde_json::json!(true);
    }
    if g.rider_ends {
        meta["rider_ends"] = serde_json::json!(true);
    }
    meta["crossing_grids"] = serde_json::json!(crate::crossings::GRIDS);
    meta["near_signals"] = serde_json::json!({"radius": crate::cost::SIGNAL_RADIUS_M, "rules": crate::cost::SIGNAL_RULES});
    let meta = serde_json::to_vec(&meta)?;
    if let Some(s) = secs.iter_mut().find(|s| s.0 == "meta") {
        s.1 = &meta;
    }
    // The snapping index, worked out now when the graph doesn't carry one.
    let index: Vec<u32> = if g.snap.is_empty() { crate::snap::build_index(g) } else { Vec::new() };
    secs.push(("snap", if g.snap.is_empty() { bytemuck::cast_slice(&index) } else { g.snap }));
    // Work out missing indexes with the same core code the streaming build uses.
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
    // Older readers skip these; only a map marked `rider_ends` is read with them.
    secs.push(("bike_ends", bytemuck::cast_slice(g.bike_ends)));
    secs.push(("foot_ends", bytemuck::cast_slice(g.foot_ends)));
    secs.push(("rider_end_bits", bytemuck::cast_slice(g.rider_end_bits)));
    secs.push(("rider_islands", bytemuck::cast_slice(g.rider_islands)));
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

pub fn load(path: &Path) -> Result<Graph> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let map: &'static memmap2::Mmap = Box::leak(Box::new(unsafe { memmap2::Mmap::map(&file)? }));
    from_bytes(&map[..])
        .with_context(|| format!("reading {}", path.display()))
        .map(|g| g.with_areas(path))
}

/// Read sections from a permanent mapping (as load does), without sidecars.
pub fn from_bytes(bytes: &'static [u8]) -> Result<Graph> {
    if bytes.len() < 16 || &bytes[..5] != b"BYWAY" {
        bail!("not a Sidewinder graph");
    }
    if &bytes[..8] != MAGIC {
        bail!(
            "an older Sidewinder graph ({}); rebuild it with this version",
            String::from_utf8_lossy(&bytes[..8])
        );
    }
    let count = u64::from_le_bytes(bytes[8..16].try_into()?) as usize;
    let mut found: HashMap<String, &'static [u8]> = HashMap::new();
    for i in 0..count {
        let row = &bytes[16 + i * 32..16 + (i + 1) * 32];
        let name = std::str::from_utf8(&row[..16])?.trim_end_matches('\0').to_string();
        let off = u64::from_le_bytes(row[16..24].try_into()?) as usize;
        let len = u64::from_le_bytes(row[24..32].try_into()?) as usize;
        found.insert(name, &bytes[off..off + len]);
    }
    let get = |n: &str| -> Result<&'static [u8]> { found.get(n).copied().with_context(|| format!("graph has no {n}")) };
    let ways = bytemuck::cast_slice::<u8, WayInfo>(get("ways")?);
    let way_sides = match found.get("way_sides").copied() {
        Some(bytes) if bytes.len() == ways.len() => bytes,
        Some(bytes) => {
            eprintln!("way_sides: {} bytes for {} ways; ignoring section", bytes.len(), ways.len());
            &[]
        }
        None => &[],
    };
    Ok(Graph {
        car_ways: found.get("car_ways").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_signs: found.get("car_signs").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_exit_index: Box::leak(Box::new(std::sync::OnceLock::new())),
        car_exits: found.get("car_exit_points").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_turn_bans: found.get("car_turn_bans").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_via_states: found.get("car_via_states").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_via_turns: found.get("car_via_turns").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_via_back: found.get("car_via_back").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_via_clones: found.get("car_via_clones").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_ends: found.get("car_ends").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        car_islands: found.get("car_islands").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        rider_ways: found.get("rider_ways").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        bike_ends: found.get("bike_ends").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        foot_ends: found.get("foot_ends").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        rider_end_bits: found.get("rider_end_bits").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        rider_islands: found.get("rider_islands").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        rider_area_bits: Box::leak(Box::new(std::sync::OnceLock::new())),
        rider_ends: rider_ends_marked(&found, get("meta")?, bytemuck::cast_slice::<u8, u32>(get("edge_from")?).len()),

        car_roads: serde_json::from_slice::<serde_json::Value>(get("meta")?)
            .ok()
            .is_some_and(|m| m["car_roads"] == true),
        coverage: found.get("coverage").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        coverage_bbox: found.get("coverage_bbox").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        area: found.get("area").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        cross_streets: found.get("cross_streets").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        cross_bridges: found.get("cross_bridges").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        cross_lights: found.get("cross_lights").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        cross_stops: found.get("cross_stops").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        near_signals: found.get("near_signals").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        has_crossings: ["cross_streets", "cross_bridges", "cross_lights"].iter().all(|n| found.contains_key(*n)),
        node_coord: bytemuck::cast_slice(get("node_coord")?),
        node_flags: bytemuck::cast_slice(get("node_flags")?),
        node_osm: bytemuck::cast_slice(get("node_osm")?),
        edge_from: bytemuck::cast_slice(get("edge_from")?),
        edge_to: bytemuck::cast_slice(get("edge_to")?),
        edge_way: bytemuck::cast_slice(get("edge_way")?),
        edge_len: bytemuck::cast_slice(get("edge_len")?),
        edge_geom: bytemuck::cast_slice(get("edge_geom")?),
        geom: bytemuck::cast_slice(get("geom")?),
        edge_climb: bytemuck::cast_slice(get("edge_climb")?),
        geom_ele: bytemuck::cast_slice(get("geom_ele")?),
        first_out: bytemuck::cast_slice(get("first_out")?),
        arc_de: bytemuck::cast_slice(get("arc_de")?),
        turn_bans: found.get("turn_bans").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        via_states: found.get("via_states").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        via_turns: found.get("via_turns").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        via_back: found.get("via_back").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        via_clones: found.get("via_clones").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        de_bearing: bytemuck::cast_slice(get("de_bearing")?),
        ways,
        way_sides,
        facility_facts: found.get("facility_facts").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        riding_speeds: found.get("riding_speeds").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        street_context: found.get("street_context").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        context_geom: found.get("context_geom").map_or(&[][..], |b| bytemuck::cast_slice(b)),
        str_offsets: bytemuck::cast_slice(get("str_offsets")?),
        str_bytes: get("str_bytes")?,
        meta: get("meta")?,
        snap: found.get("snap").copied().unwrap_or(&[]),
        edge_area: &[],
        path_names: &[],
        parks: None,
        sights: &[],
        explore_vibrant: AREA_VIBRANT,
    })
}

/// Whether a map carries complete rider facts (#92): marked in its meta,
/// with every section present and sized for its stretches. A marked map
/// missing one is read as an older map, with today's rules.
fn rider_ends_marked(found: &HashMap<String, &'static [u8]>, meta: &[u8], edges: usize) -> bool {
    let marked = serde_json::from_slice::<serde_json::Value>(meta).ok().is_some_and(|m| m["rider_ends"] == true);
    if !marked {
        return false;
    }
    let words = edges.div_ceil(32) * 2 * 4;
    ["rider_ways", "bike_ends", "foot_ends"].iter().all(|n| found.contains_key(*n))
        && found.get("rider_end_bits").is_some_and(|b| b.len() == words)
        && found.get("rider_islands").is_some_and(|b| b.len() == words)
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
}
