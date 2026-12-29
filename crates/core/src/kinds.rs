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

/// Maximum busy severity `(traffic_points - 2.0).max(0.0)` any stretch can reach
/// (`Motorway`/`Trunk` 4.0 + `lanes >= 6` 2.0 + `>= 45 mph` 2.0 - 2.0 = 6.0).
pub const MAX_BUSY_SEVERITY: f32 = 6.0;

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
/// In `WayInfo::infra`: the way's base bike priority leaves out a track
/// that serves only one direction of travel, and the direction it protects
/// gets the track's priority back as it's searched. Older graphs don't set it.
pub const INFRA_TRACK_HELD: u8 = 0x40;
/// Base bike priority for a way with a cycle track.
pub const TRACK_PRIORITY: f32 = 1.3;

/// Rough surfaces worth noting to a rider.
pub fn is_rough(surface: &str) -> bool {
    matches!(
        surface,
        "cobblestone" | "unpaved" | "compacted" | "fine_gravel" | "gravel" | "ground" | "dirt" | "grass" | "sand"
    )
}

/// High-level surface classification for route summaries.
/// Unmapped or unrecognized OSM `surface=*` tags are reported as `Unmapped`,
/// never lumped into `Unpaved`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceKind {
    Paved,
    Unpaved,
    Unmapped,
}

/// Classify an OSM `surface=*` tag value into `Paved`, `Unpaved`, or `Unmapped`.
/// Matching is ASCII case-insensitive. Empty strings and unrecognized tags
/// return `SurfaceKind::Unmapped`.
pub fn classify_surface(surface: &str) -> SurfaceKind {
    let trimmed = surface.trim();
    if trimmed.is_empty() {
        return SurfaceKind::Unmapped;
    }
    let lowered;
    let s = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        lowered = trimmed.to_ascii_lowercase();
        lowered.as_str()
    } else {
        trimmed
    };
    match s {
        "paved"
        | "asphalt"
        | "chipseal"
        | "concrete"
        | "concrete:lanes"
        | "concrete:plates"
        | "paving_stones"
        | "paving_stones:30"
        | "paving_stones:20"
        | "paving_stones:50"
        | "sett"
        | "unhewn_cobblestone"
        | "cobblestone"
        | "cobblestone:flattened"
        | "metal"
        | "metal_grid"
        | "wood"
        | "bricks"
        | "brick"
        | "tarmac"
        | "cement"
        | "bitumen"
        | "acrylic"
        | "rubber"
        | "tartan" => SurfaceKind::Paved,
        "unpaved" | "compacted" | "fine_gravel" | "gravel" | "shells" | "rock" | "pebblestone" | "ground" | "dirt" | "earth" | "grass" | "grass_paver"
        | "mud" | "sand" | "woodchips" | "snow" | "ice" | "salt" | "clay" | "laterite" | "stone" | "soil" | "loam" | "mulch" | "bark" | "gravel_turf" => {
            SurfaceKind::Unpaved
        }
        _ if s.starts_with("paved:") || s.starts_with("asphalt:") || s.starts_with("concrete:") || s.starts_with("paving_stones:") => SurfaceKind::Paved,
        _ if s.starts_with("unpaved:") || s.starts_with("gravel:") => SurfaceKind::Unpaved,
        _ => SurfaceKind::Unmapped,
    }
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
/// An all-way stop (`stop=all` beside `highway=stop`), set at build:
/// everyone stops, the busy street's traffic too. Graphs built before
/// 2026-10-15 don't have it.
pub const N_STOP_ALL: u16 = 2048;

/// Climbing along a stretch: metres up and down, the average slope (percent,
/// in the stretch's direction) and the steepest 30 m each way.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Climb {
    pub up: f32,
    pub down: f32,
    pub avg_slope: f32,
    pub max_up_fwd: f32,
    pub max_up_bwd: f32,
}

/// Compact 8-byte climbing summary for a stretch in `SWMAP005` graphs
/// (2.5× smaller than v4's 20-byte `Climb`).
///
/// - `up_dm`, `down_dm`: metres up and down in decimetres (0.1 m, saturating at
///   6553.5 m; max quantization error ±0.05 m).
/// - `avg_slope_q`: average slope in 1/256 percent (0.00390625%, clamped to
///   ±127.996%; max error ±0.002%, exact at every integer threshold and
///   symmetric under negation).
/// - `max_up_fwd_q`, `max_up_bwd_q`: steepest 30 m uphill slope each way in
///   quarter-percent (0.25%, clamped to [0%, 63.75%]; max error ±0.125%,
///   exact at 10.0%).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Climb8 {
    pub up_dm: u16,
    pub down_dm: u16,
    pub avg_slope_q: i16,
    pub max_up_fwd_q: u8,
    pub max_up_bwd_q: u8,
}

const _: () = assert!(std::mem::size_of::<Climb8>() == 8);
const _: () = assert!(std::mem::align_of::<Climb8>() == 2);

impl Climb8 {
    /// Quantize a `Climb` into its 8-byte `SWMAP005` representation.
    #[inline]
    pub fn from_climb(c: Climb) -> Self {
        let dm = |m: f32| -> u16 {
            if !m.is_finite() || m <= 0.0 {
                0
            } else {
                (m * 10.0).round().clamp(0.0, 65535.0) as u16
            }
        };
        let avg_slope_q = if !c.avg_slope.is_finite() {
            0
        } else {
            (c.avg_slope * 256.0).round().clamp(-32767.0, 32767.0) as i16
        };
        let max_q = |s: f32| -> u8 {
            if !s.is_finite() || s <= 0.0 {
                0
            } else {
                (s * 4.0).round().clamp(0.0, 255.0) as u8
            }
        };
        Self {
            up_dm: dm(c.up),
            down_dm: dm(c.down),
            avg_slope_q,
            max_up_fwd_q: max_q(c.max_up_fwd),
            max_up_bwd_q: max_q(c.max_up_bwd),
        }
    }

    /// Expand back to a `Climb`.
    #[inline(always)]
    pub fn to_climb(self) -> Climb {
        Climb {
            up: f32::from(self.up_dm) / 10.0,
            down: f32::from(self.down_dm) / 10.0,
            avg_slope: self.avg_slope(),
            max_up_fwd: f32::from(self.max_up_fwd_q) * 0.25,
            max_up_bwd: f32::from(self.max_up_bwd_q) * 0.25,
        }
    }

    /// Average slope in percent along the stretch's drawn direction.
    #[inline(always)]
    pub fn avg_slope(self) -> f32 {
        f32::from(self.avg_slope_q) * (1.0 / 256.0)
    }

    /// Directional climb `(up, down, avg_slope, steepest_30m)`.
    #[inline(always)]
    pub fn climb_dir(self, backward: bool) -> (f32, f32, f32, f32) {
        let avg = self.avg_slope();
        if !backward {
            (
                f32::from(self.up_dm) / 10.0,
                f32::from(self.down_dm) / 10.0,
                avg,
                f32::from(self.max_up_fwd_q) * 0.25,
            )
        } else {
            (
                f32::from(self.down_dm) / 10.0,
                f32::from(self.up_dm) / 10.0,
                -avg,
                f32::from(self.max_up_bwd_q) * 0.25,
            )
        }
    }
}

/// Car-only barrier and restriction hints. Riders ignore these bits.
pub const N_BLOCKS_CAR: u16 = 4096;
pub const N_CAR_BAN: u16 = 8192;
/// A barrier that blocks bikes (`N_BLOCKS_BIKE`), or walkers
/// (`N_BLOCKS_FOOT`), only because its access is `private`: on a graph
/// marked `rider_ends` it passes into the ends-only area it leads to, for a
/// trip that starts or ends there. Older binaries ignore both bits.
pub const N_PRIVATE_BIKE: u16 = 16384;
pub const N_PRIVATE_FOOT: u16 = 32768;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_points_severity_never_exceeds_max_busy_severity() {
        let lanes_cases: Vec<Option<u8>> = std::iter::once(None).chain((0u8..=12).map(Some)).chain([Some(u8::MAX)]).collect();
        let speed_cases: [Option<f32>; 19] = [
            None,
            Some(f32::NAN),
            Some(f32::NEG_INFINITY),
            Some(-10.0),
            Some(0.0),
            Some(1.0),
            Some(20.0),
            Some(40.0),
            Some(41.0),
            Some(50.0),
            Some(56.0),
            Some(60.0),
            Some(72.0),
            Some(80.0),
            Some(120.0),
            Some(149.9),
            Some(150.0),
            Some(200.0),
            Some(f32::INFINITY),
        ];
        let mut max_seen = 0.0f32;
        for rc_u8 in 0u8..20 {
            let rc = RoadClass::from_u8(rc_u8);
            for &lanes in &lanes_cases {
                for &speed in &speed_cases {
                    let sev = (traffic_points(rc, speed, lanes) - 2.0).max(0.0);
                    assert!(
                        sev <= MAX_BUSY_SEVERITY,
                        "severity {sev} exceeded MAX_BUSY_SEVERITY ({MAX_BUSY_SEVERITY}) for rc={rc:?}, lanes={lanes:?}, speed={speed:?}"
                    );
                    max_seen = max_seen.max(sev);
                }
            }
        }
        assert_eq!(max_seen, MAX_BUSY_SEVERITY, "MAX_BUSY_SEVERITY must be exact and tight");
    }
}
