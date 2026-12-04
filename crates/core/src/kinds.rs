//! The vocabulary shared by building and routing: road classes, how busy a
//! street is, bike infrastructure, what a node is, and a stretch's climb.

// ---------------------------------------------------------------- road class
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum RoadClass {
    #[default]
    Other = 0,
    Motorway,
    Trunk,
    Primary,
    Secondary,
    Tertiary,
    Residential,
    Unclassified,
    Service,
    Road,
    Track,
    Bridleway,
    Steps,
    Cycleway,
    Path,
    LivingStreet,
    Footway,
    Pedestrian,
    Platform,
    Corridor,
}

pub const ROAD_CLASS_NAMES: [&str; 20] = [
    "other",
    "motorway",
    "trunk",
    "primary",
    "secondary",
    "tertiary",
    "residential",
    "unclassified",
    "service",
    "road",
    "track",
    "bridleway",
    "steps",
    "cycleway",
    "path",
    "living_street",
    "footway",
    "pedestrian",
    "platform",
    "corridor",
];

impl RoadClass {
    /// The class and whether it's a link (primary_link is primary, linked).
    pub fn from_highway(hw: &str) -> (RoadClass, bool) {
        let (base, link) = match hw.strip_suffix("_link") {
            Some(b) => (b, true),
            None => (hw, false),
        };
        let rc = match base {
            "motorway" => RoadClass::Motorway,
            "trunk" => RoadClass::Trunk,
            "primary" => RoadClass::Primary,
            "secondary" => RoadClass::Secondary,
            "tertiary" => RoadClass::Tertiary,
            "residential" => RoadClass::Residential,
            "unclassified" => RoadClass::Unclassified,
            "service" => RoadClass::Service,
            "road" => RoadClass::Road,
            "track" => RoadClass::Track,
            "bridleway" => RoadClass::Bridleway,
            "steps" => RoadClass::Steps,
            "cycleway" => RoadClass::Cycleway,
            "path" => RoadClass::Path,
            "living_street" => RoadClass::LivingStreet,
            "footway" => RoadClass::Footway,
            "pedestrian" => RoadClass::Pedestrian,
            "platform" => RoadClass::Platform,
            "corridor" => RoadClass::Corridor,
            _ => RoadClass::Other,
        };
        (rc, link)
    }
    pub fn name(self) -> &'static str {
        ROAD_CLASS_NAMES[self as usize]
    }
    pub fn from_u8(v: u8) -> RoadClass {
        const TABLE: [RoadClass; 20] = [
            RoadClass::Other,
            RoadClass::Motorway,
            RoadClass::Trunk,
            RoadClass::Primary,
            RoadClass::Secondary,
            RoadClass::Tertiary,
            RoadClass::Residential,
            RoadClass::Unclassified,
            RoadClass::Service,
            RoadClass::Road,
            RoadClass::Track,
            RoadClass::Bridleway,
            RoadClass::Steps,
            RoadClass::Cycleway,
            RoadClass::Path,
            RoadClass::LivingStreet,
            RoadClass::Footway,
            RoadClass::Pedestrian,
            RoadClass::Platform,
            RoadClass::Corridor,
        ];
        TABLE.get(v as usize).copied().unwrap_or(RoadClass::Other)
    }
    /// Paths of their own: cycleways, footways and the like.
    pub fn is_path(self) -> bool {
        matches!(
            self,
            RoadClass::Cycleway
                | RoadClass::Footway
                | RoadClass::Path
                | RoadClass::Pedestrian
                | RoadClass::Steps
                | RoadClass::Track
                | RoadClass::Bridleway
                | RoadClass::Platform
                | RoadClass::Corridor
        )
    }
}

// ---------------------------------------------------------------- what a client shows
pub const QUIET: u8 = 0;
pub const MODERATE: u8 = 1;
pub const BUSY: u8 = 2;

/// Traffic stress tier (quiet / moderate / busy) for a stretch.
pub fn traffic_level(rc: RoadClass, link: bool, maxspeed_kmh: Option<f32>, lanes: Option<u8>) -> u8 {
    let points = traffic_points(rc, maxspeed_kmh, lanes);
    let _ = link; // links count as their road
    if points >= 2.0 {
        BUSY
    } else if points >= 1.0 {
        MODERATE
    } else {
        QUIET
    }
}

/// Traffic points before the three display levels are applied. Callers choose
/// raw lanes (runtime severity) or lanes per direction (the built level).
pub fn traffic_points(rc: RoadClass, maxspeed_kmh: Option<f32>, lanes: Option<u8>) -> f32 {
    let mut points: f32 = match rc {
        RoadClass::Motorway | RoadClass::Trunk => 4.0,
        RoadClass::Primary => 3.0,
        RoadClass::Secondary => 2.0,
        RoadClass::Tertiary => 1.0,
        _ => 0.0,
    };
    if let Some(l) = lanes {
        points += if l >= 6 {
            2.0
        } else if l >= 4 {
            1.0
        } else {
            0.0
        };
    }
    if let Some(kmh) = maxspeed_kmh.filter(|&s| s > 0.0 && s < 150.0) {
        let mph = (kmh / 1.609344).round();
        points += if mph >= 45.0 {
            2.0
        } else if mph >= 35.0 {
            1.0
        } else if mph <= 25.0 {
            -0.5
        } else {
            0.0
        };
    }
    points
}

pub const INFRA_NONE: u8 = 0;
pub const INFRA_SHARROW: u8 = 1;
pub const INFRA_PAINT: u8 = 2;
pub const INFRA_PROTECTED: u8 = 3;
pub const INFRA_PATH: u8 = 4;
pub const INFRA_NAMES: [&str; 5] = ["", "sharrow", "paint", "protected", "path"];
/// In `WayInfo::infra`: the kind for travel along the way is in bits 0-2 and
/// against it in bits 3-5. Graphs built before 2026-10-14 have one kind
/// for both ways and no marker.
pub const INFRA_BY_DIRECTION: u8 = 0x80;
/// In `WayInfo::infra`: the way's GraphHopper priority leaves out a track
/// that serves only one direction of travel (GraphHopper credits any track
/// to the whole way), and the direction it protects gets the track's
/// priority back as it's searched (#45). Older graphs don't set it.
pub const INFRA_TRACK_HELD: u8 = 0x40;
/// GraphHopper's priority for a way with a track (VERY_NICE).
pub const TRACK_PRIORITY: f32 = 1.3;

/// Rough surfaces worth noting to a rider.
pub fn is_rough(surface: &str) -> bool {
    matches!(
        surface,
        "cobblestone" | "unpaved" | "compacted" | "fine_gravel" | "gravel" | "ground" | "dirt" | "grass" | "sand"
    )
}

// Node flags.
pub const N_SIGNALS: u16 = 1;
pub const N_CROSSING: u16 = 2;
pub const N_CROSSING_MARKED: u16 = 4;
pub const N_CROSSING_UNMARKED: u16 = 8;
pub const N_BLOCKS_BIKE: u16 = 16;
pub const N_BLOCKS_FOOT: u16 = 32;
pub const N_STOP: u16 = 64;
pub const N_GIVE_WAY: u16 = 128;
pub const N_BARRIER: u16 = 256;
pub const N_TURN_BAN: u16 = 512;
pub const N_VIA_BAN: u16 = 1024;
/// An all-way stop (`stop=all` beside `highway=stop`), set at build (#37):
/// everyone stops, the busy street's traffic too. Graphs built before
/// 2026-10-15 don't have it.
pub const N_STOP_ALL: u16 = 2048;

/// Climbing along a stretch: metres up and down, the average slope (percent,
/// in the stretch's direction) and the steepest 30 m each way.
#[repr(C)]
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Climb {
    pub up: f32,
    pub down: f32,
    pub avg_slope: f32,
    pub max_up_fwd: f32,
    pub max_up_bwd: f32,
}

/// Car-only barrier and restriction hints. Riders ignore these bits.
pub const N_BLOCKS_CAR: u16 = 4096;
pub const N_CAR_BAN: u16 = 8192;
/// A barrier that blocks bikes (`N_BLOCKS_BIKE`), or walkers
/// (`N_BLOCKS_FOOT`), only because its access is `private` (#92): on a map
/// marked `rider_ends` it passes into the ends-only area it leads to, for a
/// trip that starts or ends there. Older binaries ignore both bits.
pub const N_PRIVATE_BIKE: u16 = 16384;
pub const N_PRIVATE_FOOT: u16 = 32768;
