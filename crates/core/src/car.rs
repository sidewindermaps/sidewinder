// Car turn duration sigmoid (`osrm_turn`):
// Ported from OSRM `profiles/car.lua` (`process_turn`, https://github.com/Project-OSRM/osrm-backend),
// Copyright (c) Project OSRM contributors, under the BSD-2-Clause License.
// Modified for Sidewinder: Rust types, configurable delay knobs, and left-hand support.

//! Stored car facts. No rider model reads them.
use bytemuck::{Pod, Zeroable};

/// What a car may do on a way: its free-flow speed each way (km/h, 0 where a
/// car may not go that way) and a few flags.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq, Eq)]
pub struct CarWay {
    /// Along the way as drawn, and against it.
    pub fwd: u8,
    pub bwd: u8,
    pub flags: u8,
    pub _pad: u8,
}

/// Private, `destination`, `delivery` and the like: usable at a trip's ends only.
pub const CAR_ENDS_ONLY: u8 = 1;
/// Direction-specific ends-only access, alongside the undirected flag above.
pub const CAR_ENDS_FWD: u8 = 16;
pub const CAR_ENDS_BWD: u8 = 32;
/// `toll=yes`.
pub const CAR_TOLL: u8 = 2;
/// A ferry that takes cars: stored speeds come from duration and whole-way length.
pub const CAR_FERRY: u8 = 4;
/// Signed for directions: destination, destination:ref or junction:ref.
pub const CAR_SIGNED: u8 = 8;

/// Sparse signs, keyed by final graph way number. Strings use the graph pool.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug)]
pub struct CarSign {
    pub way: u32,
    pub destination: u32,
    pub destination_ref: u32,
    pub junction_ref: u32,
}
/// Sparse exits, sorted by OSM node ID. `point == NONE` means `location` is
/// a junction; otherwise it is a stretch and `point` indexes its stored geometry.
/// Geometry-only exits do not split rider stretches. Unnumbered exits have a row.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug)]
pub struct CarExit {
    pub node: i64,
    pub location: u32,
    pub point: u32,
    pub ref_: u32,
    pub name: u32,
}

// The car model. Only a metric whose
// `rules` is "car" reads anything below; rider models never do.

use crate::cost::Metric;
use crate::graph::Graph;

/// The fastest a stored car speed can be, km/h (Step 2 caps at build). The
/// straight-line bound of lazy car weights divides by it.
pub const MAX_KMH: f32 = 150.0;

/// The longest leg a drive plans, in a straight line, metres (the MVP's cap).
/// A leg over it answers 400 `too_far`, except on a server map whose
/// hierarchy carries car weights.
pub const LEG_MAX_M: f64 = 100_000.0;

/// Settled directions one drive may spend across all its legs, on top of
/// each search's own limit (`search::MAX_SETTLED`).
pub const REQUEST_WORK: usize = 16_000_000;

/// What a drive too long, or too much work, is told.
pub const TOO_FAR: &str = "That's too far to plan by car yet.";
/// What a car request on a map without car facts is told.
pub const NO_DRIVING: &str = "There's no driving map there yet.";

/// A way's car facts, when the map has them.
#[inline]
pub fn way(g: &Graph, de: u32) -> Option<&'static CarWay> {
    g.car_ways.get(g.edge_way((de >> 1) as usize) as usize)
}

/// A direction's stored car speed, km/h (0 where a car may not go). Ends-only
/// directions keep their speed: the search, not the weight, limits them.
#[inline]
pub fn speed(g: &Graph, de: u32) -> u8 {
    match way(g, de) {
        Some(c) if de & 1 == 0 => c.fwd,
        Some(c) => c.bwd,
        None => 0,
    }
}

/// Whether a car may drive this direction at all, at a trip's ends included.
#[inline]
pub fn usable(g: &Graph, de: u32) -> bool {
    speed(g, de) > 0
}

/// Whether a direction is open to cars only at a trip's ends: the whole way
/// is private or `destination`, or this direction is (`CAR_ENDS_FWD`/`BWD`).
/// A restricted direction never makes its public reverse private.
#[inline]
pub fn ends_only(c: &CarWay, de: u32) -> bool {
    c.flags & CAR_ENDS_ONLY != 0 || c.flags & if de & 1 == 0 { CAR_ENDS_FWD } else { CAR_ENDS_BWD } != 0
}

/// The ends-only area a stretch belongs to (`car_ends`, sorted by stretch).
pub fn area_of(g: &Graph, e: u32) -> Option<u32> {
    g.car_ends.binary_search_by_key(&e, |r| r[0]).ok().map(|i| g.car_ends[i][1])
}

/// How many directions a drive's end may reach on public roads alone before
/// it isn't shut in (`Ends::of`). A parking lot's one-way entrance reaches a
/// handful; any street with a way out reaches far more.
pub const SHUT_IN: usize = 1_000;

/// The ends-only areas one drive may use: its start's and its destination's,
/// looked up once per search. Checked where the search relaxes a stretch,
/// never in a metric's weights, which every request on a map shares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ends {
    areas: Vec<u32>,
}

impl Ends {
    /// No ends-only areas opened: public car roads only.
    pub fn empty() -> Ends {
        Ends { areas: Vec::new() }
    }

    /// The ends-only areas a drive starting on `from` may leave through:
    /// `from`'s own area and any area bounding a forward shut-in from `from`.
    pub fn from(m: &Metric, from: u32) -> Ends {
        let g = m.g;
        let cap = SHUT_IN.min((g.n_edges() / 2).max(2));
        let mut areas: Vec<u32> = area_of(g, from).into_iter().collect();
        areas.extend(shut_in_capped(m, from, crate::graph::NONE, true, cap));
        areas.sort_unstable();
        areas.dedup();
        Ends { areas }
    }

    /// The ends-only areas a drive ending on `to` may enter through:
    /// `to`'s own area and any area bounding a backward shut-in into `to`.
    pub fn to(m: &Metric, to: u32) -> Ends {
        let g = m.g;
        let cap = SHUT_IN.min((g.n_edges() / 2).max(2));
        let mut areas: Vec<u32> = area_of(g, to).into_iter().collect();
        areas.extend(shut_in_capped(m, to, crate::graph::NONE, false, cap));
        areas.sort_unstable();
        areas.dedup();
        Ends { areas }
    }

    /// The areas of the stretches a drive starts and ends on, and those an
    /// end is shut in by: a public one-way in whose only ways out (or, at the
    /// destination, in) are private, which the build's areas, judged without
    /// direction, don't take in. Island checks count private roads, so such
    /// an end is snapped to; without this it would find no way through.
    pub fn of(m: &Metric, from: u32, to: u32) -> Ends {
        let g = m.g;
        let mut areas: Vec<u32> = [from, to].iter().filter_map(|&e| area_of(g, e)).collect();
        areas.extend(shut_in(m, from, to, true));
        areas.extend(shut_in(m, to, from, false));
        areas.sort_unstable();
        areas.dedup();
        Ends { areas }
    }

    /// The areas of the ends alone (`of` without its shut-in checks).
    pub fn at(g: &Graph, from: u32, to: u32) -> Ends {
        let mut areas: Vec<u32> = [from, to].iter().filter_map(|&e| area_of(g, e)).collect();
        areas.dedup();
        Ends { areas }
    }

    /// Whether no ends-only areas were opened for this drive.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.areas.is_empty()
    }

    /// Whether ends-only area `area` is opened by this drive.
    #[inline]
    pub fn contains(&self, area: u32) -> bool {
        self.areas.contains(&area)
    }

    /// Whether the drive may use this direction: any public one, and an
    /// ends-only one only in its start's or destination's areas.
    #[inline]
    pub fn admits(&self, g: &Graph, de: u32) -> bool {
        let Some(c) = way(g, de) else { return true };
        if !ends_only(c, de) {
            return true;
        }
        area_of(g, de >> 1).is_some_and(|a| self.areas.contains(&a))
    }
}

/// The areas of the ends-only directions bounding what a drive can reach
/// from stretch `e` (`forward`), or reach it from, on public roads alone,
/// when that's under `SHUT_IN` directions and leaves out the other end's
/// stretch; none otherwise. Turns and car barriers count; via-way bans don't
/// (a relaxation: it can only find an end less shut in than it is).
fn shut_in(m: &Metric, e: u32, other: u32, forward: bool) -> Vec<u32> {
    let cap = SHUT_IN.min((m.g.n_edges() / 2).max(2));
    shut_in_capped(m, e, other, forward, cap)
}

fn shut_in_capped(m: &Metric, e: u32, other: u32, forward: bool, cap: usize) -> Vec<u32> {
    let base = m.without_overlay();
    let m = &base;
    let g = m.g;
    if e == other {
        return Vec::new();
    }
    let public = |de: u32| way(g, de).is_none_or(|c| !ends_only(c, de));
    let mut queue: Vec<u32> = [e * 2, e * 2 + 1].into_iter().filter(|&de| m.usable(de) && public(de)).collect();
    let mut seen: std::collections::HashSet<u32> = queue.iter().copied().collect();
    let mut areas = Vec::new();
    let mut turns = Vec::new();
    let mut at = 0;
    while at < queue.len() {
        let de = queue[at];
        at += 1;
        let v = if forward { g.head(de) } else { g.tail(de) };
        if forward {
            m.turns_from(de, &mut turns);
        }
        for (i, &arc) in g.out_arcs(v).iter().enumerate() {
            // Forward, the directions leaving de's end; backward, those arriving at its start.
            let (next, turn) = if forward { (arc, turns[i]) } else { (arc ^ 1, m.turn(arc ^ 1, de)) };
            if !m.usable(next) || !turn.is_finite() || seen.contains(&next) {
                continue;
            }
            if !public(next) {
                areas.extend(area_of(g, next >> 1));
                continue;
            }
            // Public roads join the two ends: nothing private is needed.
            if next >> 1 == other || queue.len() >= cap {
                return Vec::new();
            }
            seen.insert(next);
            queue.push(next);
        }
    }
    areas
}

/// The car model's delays, seconds. OSRM's turn sigmoid and oncoming wait
/// (car.lua); a light's wait is ours (OSRM's is 2 s).
/// For sensitivity runs, `SIDEWINDER_CAR_KNOBS` takes a JSON object of them;
/// the server never sets it.
#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Knobs {
    pub signal: f32,
    /// A light this close behind, on the stretch just driven, was the same junction's.
    pub signal_cluster_m: f32,
    pub stop: f32,
    pub give_way: f32,
    /// The turn sigmoid's top (OSRM's `turn_penalty`).
    pub turn: f32,
    /// Crossing oncoming traffic (OSRM's `oncoming_turn_penalty`).
    pub oncoming: f32,
}

impl Knobs {
    /// Whether all turn and wait delay knobs are finite and nonnegative.
    pub fn nonnegative(&self) -> bool {
        [self.signal, self.signal_cluster_m, self.stop, self.give_way, self.turn, self.oncoming]
            .into_iter()
            .all(|v| v.is_finite() && v >= 0.0)
    }

    /// Parses a `Knobs` JSON object strictly, rejecting missing or unknown fields
    /// even though `Knobs` uses `#[serde(default)]` for environment overrides.
    pub fn from_strict_json(v: &serde_json::Value) -> anyhow::Result<Self> {
        let raw = v.as_object().ok_or_else(|| anyhow::anyhow!("car_knobs must be a JSON object"))?;
        let parsed: Self = serde_json::from_value(v.clone()).map_err(|e| anyhow::anyhow!("invalid car_knobs: {e}"))?;
        let expected = serde_json::to_value(parsed)?;
        let expected_obj = expected.as_object().expect("Knobs serializes as object");
        anyhow::ensure!(
            raw.len() == expected_obj.len() && expected_obj.keys().all(|field| raw.contains_key(field)),
            "car_knobs has missing or unknown fields"
        );
        Ok(parsed)
    }
}

impl Default for Knobs {
    fn default() -> Self {
        Knobs {
            signal: 8.0,
            signal_cluster_m: 40.0,
            stop: 2.0,
            give_way: 1.0,
            turn: 7.5,
            oncoming: 2.0,
        }
    }
}

/// The car's delays: the defaults, or `SIDEWINDER_CAR_KNOBS` (bench only).
pub fn knobs() -> &'static Knobs {
    static K: std::sync::OnceLock<Knobs> = std::sync::OnceLock::new();
    K.get_or_init(|| parse_knobs(crate::env::var("CAR_KNOBS").ok().as_deref()))
}

pub(crate) fn parse_knobs(raw: Option<&str>) -> Knobs {
    let Some(v) = raw else {
        return Knobs::default();
    };
    match serde_json::from_str(v) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("warning: ignoring malformed SIDEWINDER_CAR_KNOBS ({e}); using defaults");
            Knobs::default()
        }
    }
}

/// OSRM's turn duration (car.lua, `process_turn`): a sigmoid that saturates
/// at `max` seconds, cheaper turning away from oncoming traffic (`turn_bias`
/// 1.075, mirrored where traffic drives on the left), plus a wait for a gap
/// when crossing oncoming traffic, except on roundabouts. `angle` is degrees,
/// positive to the right (`cost::angle_delta`).
pub fn osrm_turn(angle: f32, left_hand: bool, max: f32, oncoming: f32, roundabout: bool) -> f32 {
    let bias: f32 = if left_hand { 1.0 / 1.075 } else { 1.075 };
    let mut secs = if angle >= 0.0 {
        max / (1.0 + (-((13.0 / bias) * angle / 180.0 - 6.5 * bias)).exp())
    } else {
        max / (1.0 + (-((13.0 * bias) * -angle / 180.0 - 6.5 / bias)).exp())
    };
    let crosses = if left_hand { angle > 0.0 } else { angle < 0.0 };
    if crosses && !roundabout {
        let sharpness = 1.0 / (1.0 + (-(13.0 * angle.abs() / 180.0 - 3.25)).exp());
        secs += oncoming * sharpness;
    }
    secs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_cost_like_osrms() {
        let right = osrm_turn(90.0, false, 7.5, 2.0, false);
        let left = osrm_turn(-90.0, false, 7.5, 2.0, false);
        let straight = osrm_turn(0.0, false, 7.5, 2.0, false);
        assert!((right - 2.1).abs() < 0.1, "{right}");
        assert!((left - 7.3).abs() < 0.1, "{left}");
        assert!(straight < 0.1, "{straight}");
        // Without the oncoming wait (a roundabout), a left is the sigmoid alone.
        let ring = osrm_turn(-90.0, false, 7.5, 2.0, true);
        assert!((ring - 5.4).abs() < 0.1, "{ring}");
        // Mirrored where traffic drives on the left.
        let mirrored = osrm_turn(90.0, true, 7.5, 2.0, false);
        assert!((mirrored - left).abs() < 1e-4);
        assert!((osrm_turn(-90.0, true, 7.5, 2.0, false) - right).abs() < 1e-4);
    }

    #[test]
    fn a_restricted_direction_leaves_its_reverse_public() {
        let c = CarWay {
            fwd: 30,
            bwd: 30,
            flags: CAR_ENDS_FWD,
            _pad: 0,
        };
        assert!(ends_only(&c, 0));
        assert!(!ends_only(&c, 1));
        let both = CarWay { flags: CAR_ENDS_ONLY, ..c };
        assert!(ends_only(&both, 0) && ends_only(&both, 1));
    }

    #[test]
    fn parse_knobs_falls_back_on_malformed_json() {
        let def = Knobs::default();
        let bad = parse_knobs(Some("{not valid json"));
        assert_eq!(bad.turn, def.turn);
        assert_eq!(bad.signal, def.signal);
        let good = parse_knobs(Some(r#"{"signal": 12.5}"#));
        assert_eq!(good.signal, 12.5);
        assert_eq!(good.turn, def.turn);
    }

    #[test]
    fn knobs_nonnegative_rejects_negative_and_non_finite() {
        let def = Knobs::default();
        assert!(def.nonnegative());
        for bad in [
            Knobs { signal: -0.1, ..def },
            Knobs { stop: -1.0, ..def },
            Knobs { give_way: -1.0, ..def },
            Knobs { turn: -0.5, ..def },
            Knobs { oncoming: -0.5, ..def },
            Knobs { signal_cluster_m: -1.0, ..def },
            Knobs { signal: f32::NAN, ..def },
            Knobs { turn: f32::INFINITY, ..def },
            Knobs {
                oncoming: f32::NEG_INFINITY,
                ..def
            },
        ] {
            assert!(!bad.nonnegative(), "{bad:?}");
        }
    }
}
