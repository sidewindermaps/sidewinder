//! Graph record types, way flags, and hot/cold storage layouts.

use crate::kinds::{Climb, Climb8, RoadClass};
use bytemuck::{Pod, Zeroable};
use std::sync::Arc;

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

/// Scofflaw and regional way facts.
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

// Extended per-way flags (`Graph::way_flags`, 32 spare bits per way in v4/v5).
/// A bike-accessible street closed to private motor vehicles (`motor_vehicle=no`,
/// `motorcar=no`, `vehicle=no`, `access=no`, or `highway=busway`).
pub const WF_CAR_FREE: u32 = 1;
/// A car-free street shared with buses, PSVs, or taxis (`highway=busway`,
/// `bus`/`psv`/`taxi` permitted, or a busway/share_busway tag). Always paired
/// with `WF_CAR_FREE`.
pub const WF_BUS_BIKE: u32 = 2;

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
    pub(super) fn from_bits(bits: u8) -> Self {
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
    /// Scofflaw permissions and left-hand traffic flag.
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

/// Hot per-stretch routing facts packed into one 16-byte record (4 stretches
/// per 64-byte cache line), replacing v4's four parallel arrays (`edge_from`,
/// `edge_to`, `edge_way`, `edge_len`) in `SWMAP005`.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq)]
pub struct HotEdge {
    pub from: u32,
    pub to: u32,
    pub way: u32,
    pub len: f32,
}

const _: () = assert!(std::mem::size_of::<HotEdge>() == 16);
const _: () = assert!(std::mem::align_of::<HotEdge>() == 4);

/// `HotWay::smooth_extra` bit 4: precomputed `kinds::is_rough(surface)`.
pub const HW_ROUGH: u8 = 1 << 4;
/// `HotWay::smooth_extra` bit 5: precomputed `!name_is_empty(name)`.
pub const HW_HAS_NAME: u8 = 1 << 5;

/// Hot per-way routing facts packed into one 32-byte record (2 ways per
/// 64-byte cache line), replacing v4's 56-byte `WayInfo` in the hot path of
/// `SWMAP005`. All five float fields retain full `f32` precision.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq)]
pub struct HotWay {
    /// Posted speed in km/h each way along the way; NaN when it isn't posted.
    pub maxspeed_fwd: f32,
    pub maxspeed_bwd: f32,
    /// Base bike priority (1.0 neutral).
    pub bike_priority: f32,
    /// Base bike speed each way (km/h, before hills; 0 on ferries).
    pub bike_speed_fwd: f32,
    pub bike_speed_bwd: f32,
    pub flags: u8,
    pub flags2: u8,
    pub flags3: u8,
    /// Bike infrastructure (`kinds::INFRA_*`).
    pub infra: u8,
    /// Lanes tagged (0 when not).
    pub lanes: u8,
    /// Base foot priority code (10 neutral).
    pub foot_priority: u8,
    /// Width in decimetres (`NO_WIDTH` when not tagged).
    pub max_width: u8,
    /// Packed: bits 0..5 = `road_class` (0..=19), bits 5..7 = `level` (0..=2),
    /// bit 7 = `link` (0 or 1).
    pub rc_level_link: u8,
    /// Packed: bits 0..3 = `bike_net` (0..=4), bits 3..6 = `foot_net` (0..=4),
    /// bits 6..8 = `foot` (`FOOT_FWD | FOOT_BWD`).
    pub net_foot: u8,
    /// Packed: low nibble = `mtb` (0..=15, saturating), high nibble = `sac` (0..=15).
    pub mtb_sac: u8,
    /// Packed: low nibble = `smoothness` (0..=15), bit 4 = `HW_ROUGH`,
    /// bit 5 = `HW_HAS_NAME`, bits 6..8 = 0 (reserved).
    pub smooth_extra: u8,
    /// Non-zero hash tag of `ColdWay::name` when named, 0 when unnamed.
    /// Rejects almost all mismatched-name median-link checks without reading
    /// `ways_cold` or the string table.
    pub name_tag: u8,
}

const _: () = assert!(std::mem::size_of::<HotWay>() == 32);
const _: () = assert!(std::mem::align_of::<HotWay>() == 4);

impl HotWay {
    /// Non-zero 1..=255 pre-filter tag for a non-empty string ID.
    #[inline(always)]
    pub fn compute_name_tag(name_id: u32) -> u8 {
        ((name_id.wrapping_mul(0x9e37_79b9) >> 24) % 255) as u8 + 1
    }

    /// Pack a `WayInfo` into `HotWay` with precomputed surface roughness and name presence.
    #[inline(always)]
    pub fn from_way_info(w: &WayInfo, is_rough: bool, has_name: bool) -> Self {
        let rc = w.road_class.min(31);
        let lv = w.level.min(3);
        let link = u8::from(w.link != 0);
        let bnet = w.bike_net.min(7);
        let fnet = w.foot_net.min(7);
        let foot = w.foot & 3;
        let mtb = w.mtb.min(15);
        let sac = w.sac.min(15);
        let smooth = w.smoothness.min(15);
        let mut smooth_extra = smooth;
        if is_rough {
            smooth_extra |= HW_ROUGH;
        }
        if has_name {
            smooth_extra |= HW_HAS_NAME;
        }
        Self {
            maxspeed_fwd: w.maxspeed_fwd,
            maxspeed_bwd: w.maxspeed_bwd,
            bike_priority: w.bike_priority,
            bike_speed_fwd: w.bike_speed_fwd,
            bike_speed_bwd: w.bike_speed_bwd,
            flags: w.flags,
            flags2: w.flags2,
            flags3: w.flags3,
            infra: w.infra,
            lanes: w.lanes,
            foot_priority: w.foot_priority,
            max_width: w.max_width,
            rc_level_link: rc | (lv << 5) | (link << 7),
            net_foot: bnet | (fnet << 3) | (foot << 6),
            mtb_sac: mtb | (sac << 4),
            smooth_extra,
            name_tag: if has_name { Self::compute_name_tag(w.name) } else { 0 },
        }
    }

    /// On-the-fly view of a v4 `WayInfo` (without baked string flags).
    #[inline(always)]
    pub fn from_way_info_hot(w: &WayInfo) -> Self {
        Self::from_way_info(w, false, false)
    }

    /// Reconstruct a full `WayInfo` by combining `HotWay` with `ColdWay`.
    #[inline(always)]
    pub fn to_way_info(self, cold: ColdWay) -> WayInfo {
        WayInfo {
            osm_id: cold.osm_id(),
            name: cold.name,
            ref_: cold.ref_,
            surface: cold.surface,
            maxspeed_fwd: self.maxspeed_fwd,
            maxspeed_bwd: self.maxspeed_bwd,
            bike_priority: self.bike_priority,
            bike_speed_fwd: self.bike_speed_fwd,
            bike_speed_bwd: self.bike_speed_bwd,
            road_class: self.road_class(),
            link: self.link(),
            lanes: self.lanes,
            bike_net: self.bike_net(),
            foot_net: self.foot_net(),
            flags: self.flags,
            flags2: self.flags2,
            infra: self.infra,
            level: self.level(),
            mtb: self.mtb(),
            sac: self.sac(),
            smoothness: self.smoothness(),
            foot: self.foot(),
            foot_priority: self.foot_priority,
            max_width: self.max_width,
            flags3: self.flags3,
        }
    }

    #[inline(always)]
    pub fn road_class(self) -> u8 {
        self.rc_level_link & 31
    }
    #[inline(always)]
    pub fn rc(self) -> RoadClass {
        RoadClass::from_u8(self.road_class())
    }
    #[inline(always)]
    pub fn level(self) -> u8 {
        (self.rc_level_link >> 5) & 3
    }
    #[inline(always)]
    pub fn link(self) -> u8 {
        self.rc_level_link >> 7
    }
    #[inline(always)]
    pub fn bike_net(self) -> u8 {
        self.net_foot & 7
    }
    #[inline(always)]
    pub fn foot_net(self) -> u8 {
        (self.net_foot >> 3) & 7
    }
    #[inline(always)]
    pub fn foot(self) -> u8 {
        self.net_foot >> 6
    }
    #[inline(always)]
    pub fn set_foot(&mut self, foot: u8) {
        self.net_foot = (self.net_foot & 0x3f) | ((foot & 3) << 6);
    }
    #[inline(always)]
    pub fn mtb(self) -> u8 {
        self.mtb_sac & 15
    }
    #[inline(always)]
    pub fn sac(self) -> u8 {
        self.mtb_sac >> 4
    }
    #[inline(always)]
    pub fn smoothness(self) -> u8 {
        self.smooth_extra & 15
    }
    #[inline(always)]
    pub fn is_rough(self) -> bool {
        self.smooth_extra & HW_ROUGH != 0
    }
    #[inline(always)]
    pub fn has_name(self) -> bool {
        self.smooth_extra & HW_HAS_NAME != 0
    }
    #[inline(always)]
    pub fn has(self, flag: u8) -> bool {
        self.flags & flag != 0
    }
    #[inline(always)]
    pub fn has2(self, flag: u8) -> bool {
        self.flags2 & flag != 0
    }
    #[inline(always)]
    pub fn has3(self, flag: u8) -> bool {
        self.flags3 & flag != 0
    }
    #[inline(always)]
    pub fn infra_for(self, against: bool) -> u8 {
        if self.infra & crate::kinds::INFRA_BY_DIRECTION == 0 {
            return self.infra;
        }
        if against { (self.infra >> 3) & 7 } else { self.infra & 7 }
    }
    #[inline(always)]
    pub fn infra_best(self) -> u8 {
        self.infra_for(false).max(self.infra_for(true))
    }
    #[inline(always)]
    pub fn is_car_only_non_trunk(self) -> bool {
        self.rc() != RoadClass::Trunk && !self.has(W_BIKE | W_FOOT) && self.has3(W3_CLOSED)
    }
    #[inline(always)]
    pub fn maxspeed(self, backward: bool) -> Option<f32> {
        let v = if backward { self.maxspeed_bwd } else { self.maxspeed_fwd };
        (!v.is_nan()).then_some(v)
    }
}

/// Cold post-search per-way display/metadata fields split out of `WayInfo`
/// into `ways_cold` in `SWMAP005` so search never faults these pages.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq, Eq)]
pub struct ColdWay {
    pub osm_id_lo: u32,
    pub osm_id_hi: u32,
    pub name: u32,
    pub ref_: u32,
    pub surface: u32,
}

const _: () = assert!(std::mem::size_of::<ColdWay>() == 20);
const _: () = assert!(std::mem::align_of::<ColdWay>() == 4);

impl ColdWay {
    #[inline(always)]
    pub fn from_way_info(w: &WayInfo) -> Self {
        let bits = w.osm_id as u64;
        Self {
            osm_id_lo: bits as u32,
            osm_id_hi: (bits >> 32) as u32,
            name: w.name,
            ref_: w.ref_,
            surface: w.surface,
        }
    }

    #[inline(always)]
    pub fn osm_id(self) -> i64 {
        (u64::from(self.osm_id_lo) | (u64::from(self.osm_id_hi) << 32)) as i64
    }
}

/// String lookup helper over raw string-table slices.
#[inline]
pub fn str_at<'a>(str_offsets: &[u32], str_bytes: &'a [u8], id: u32) -> &'a str {
    let i = id as usize;
    let Some(pair) = i.checked_add(2).and_then(|end| str_offsets.get(i..end)) else {
        return "";
    };
    let (a, b) = (pair[0] as usize, pair[1] as usize);
    str_bytes.get(a..b).and_then(|s| std::str::from_utf8(s).ok()).unwrap_or("")
}

/// Split a `WayInfo` into `SWMAP005` `(HotWay, ColdWay)` using the graph's string table.
#[inline]
pub fn split_way(w: &WayInfo, str_offsets: &[u32], str_bytes: &[u8]) -> (HotWay, ColdWay) {
    let is_rough = crate::kinds::is_rough(str_at(str_offsets, str_bytes, w.surface));
    let has_name = !str_at(str_offsets, str_bytes, w.name).is_empty();
    (HotWay::from_way_info(w, is_rough, has_name), ColdWay::from_way_info(w))
}

/// Storage layout of per-stretch and per-way arrays in a loaded `Graph`.
#[derive(Clone, Copy)]
pub enum GraphLayout {
    /// `SWMAP004`: separate per-edge arrays, 20-byte `Climb`, 56-byte `WayInfo`.
    V4 {
        edge_from: &'static [u32],
        edge_to: &'static [u32],
        edge_way: &'static [u32],
        edge_len: &'static [f32],
        edge_climb: &'static [Climb],
        ways: &'static [WayInfo],
    },
    /// `SWMAP005`: interleaved 16-byte `HotEdge`, 8-byte `Climb8`, split 32-byte `HotWay` + 20-byte `ColdWay`.
    V5 {
        edges_hot: &'static [HotEdge],
        edge_climb_q: &'static [Climb8],
        ways_hot: &'static [HotWay],
        ways_cold: &'static [ColdWay],
    },
}

#[doc(hidden)]
pub type NearbyStops = Arc<(Vec<u32>, Vec<u32>)>;
