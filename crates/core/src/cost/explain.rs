//! Opt-in cost-model breakdown (`explain: true`) for any route under its active `Metric`.
//!
//! Strictly derived from the active cost model's actual multiplicative priority
//! factors, distance-influence term, turn/crossing penalties, side-of-street
//! factors, and avoid overlays. Multiplicative priority terms are decomposed
//! via exact logarithmic-mean (LMDI) attribution so:
//! - every penalty factor (`priority < 1`) has a positive contribution,
//! - every bonus factor (`priority > 1`) has a negative contribution,
//! - every neutral factor (`priority == 1`) has zero contribution, and
//! - `physical_duration + sum(factors) == generalized_cost`.

use super::metric::{Hills, Metric, Rules};
use super::rules::{
    WayView, bike_priority_of, calm_streets, class_dial_index_view, courier_priority_of, direct_streets, explore_streets, fast_road, foot_priority_of,
    reference_calm_streets, sight_priority, step_free_priority, walk_calm_streets, walk_direct_streets, walk_explore_streets, walk_is_vibrant_busy,
};
use crate::graph::{self, Graph};
use crate::kinds::{self, RoadClass};
use crate::route::Route;
use crate::search::sides;
use crate::summary::{tenth, traffic_level_of};
use serde::{Deserialize, Serialize};

/// Maximum top cost-contributing stretches included in an explanation.
const MAX_TOP_STRETCHES: usize = 5;

const LEVELS: [&str; 3] = ["quiet", "moderate", "busy"];

/// Aggregated cost-model penalty/bonus breakdown in generalized-cost seconds.
/// Positive values indicate modeled penalties; negative values indicate modeled
/// bonuses (e.g. cycleways, parks, vibrant streets).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostFactors {
    pub avoid: f64,
    pub busyness: f64,
    pub character: f64,
    pub crossings: f64,
    pub detour: f64,
    pub hills: f64,
    pub infra: f64,
    pub modifiers: f64,
    pub parks_and_vibrant: f64,
    pub road_class: f64,
    pub turns: f64,
}

impl CostFactors {
    fn add(&mut self, other: &Self) {
        self.avoid += other.avoid;
        self.busyness += other.busyness;
        self.character += other.character;
        self.crossings += other.crossings;
        self.detour += other.detour;
        self.hills += other.hills;
        self.infra += other.infra;
        self.modifiers += other.modifiers;
        self.parks_and_vibrant += other.parks_and_vibrant;
        self.road_class += other.road_class;
        self.turns += other.turns;
    }

    pub fn sum(&self) -> f64 {
        self.avoid
            + self.busyness
            + self.character
            + self.crossings
            + self.detour
            + self.hills
            + self.infra
            + self.modifiers
            + self.parks_and_vibrant
            + self.road_class
            + self.turns
    }

    fn rounded_to_target(&self, target_dm: i64) -> Self {
        let raw = [
            self.avoid,
            self.busyness,
            self.character,
            self.crossings,
            self.detour,
            self.hills,
            self.infra,
            self.modifiers,
            self.parks_and_vibrant,
            self.road_class,
            self.turns,
        ];
        let mut dm = [0i64; 11];
        let mut err = [0.0f64; 11];
        let mut sum_dm = 0i64;
        for i in 0..11 {
            let scaled = raw[i] * 10.0;
            let rounded = scaled.round() as i64;
            dm[i] = rounded;
            err[i] = scaled - rounded as f64;
            sum_dm += rounded;
        }
        let diff = target_dm - sum_dm;
        if diff != 0 {
            let mut order: Vec<usize> = (0..11).filter(|&i| raw[i] != 0.0).collect();
            if order.is_empty() {
                order.push(9); // road_class fallback if all raw factors are zero
            }
            if diff > 0 {
                order.sort_by(|&a, &b| err[b].total_cmp(&err[a]).then(raw[b].abs().total_cmp(&raw[a].abs())).then(a.cmp(&b)));
                for k in 0..diff as usize {
                    dm[order[k % order.len()]] += 1;
                }
            } else {
                order.sort_by(|&a, &b| err[a].total_cmp(&err[b]).then(raw[b].abs().total_cmp(&raw[a].abs())).then(a.cmp(&b)));
                for k in 0..(-diff) as usize {
                    dm[order[k % order.len()]] -= 1;
                }
            }
        }
        let f = |i: usize| dm[i] as f64 / 10.0 + 0.0;
        Self {
            avoid: f(0),
            busyness: f(1),
            character: f(2),
            crossings: f(3),
            detour: f(4),
            hills: f(5),
            infra: f(6),
            modifiers: f(7),
            parks_and_vibrant: f(8),
            road_class: f(9),
            turns: f(10),
        }
    }

    fn primary_penalty_factor(&self) -> &'static str {
        let entries: [(&'static str, f64); 11] = [
            ("busyness", self.busyness),
            ("crossings", self.crossings),
            ("roadClass", self.road_class),
            ("turns", self.turns),
            ("hills", self.hills),
            ("avoid", self.avoid),
            ("modifiers", self.modifiers),
            ("character", self.character),
            ("detour", self.detour),
            ("infra", self.infra),
            ("parksAndVibrant", self.parks_and_vibrant),
        ];
        // Earlier entries win ties deterministically.
        let mut best_name = entries[0].0;
        let mut best_val = entries[0].1;
        for (name, val) in entries.into_iter().skip(1) {
            if val > best_val {
                best_val = val;
                best_name = name;
            }
        }
        best_name
    }
}

/// One contiguous stretch of a route contributing modeled penalty seconds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExplainedStretch {
    pub distance: f64,
    pub duration: f64,
    pub from: usize,
    pub generalized_cost: f64,
    pub infra: String,
    pub penalty_seconds: f64,
    pub primary_factor: String,
    pub road_class: String,
    pub street: String,
    pub to: usize,
    pub traffic: String,
}

/// Cost-model breakdown for a route, strictly derived from the active `Metric`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteExplanation {
    pub factors: CostFactors,
    pub generalized_cost: f64,
    pub physical_duration: f64,
    pub top_stretches: Vec<ExplainedStretch>,
    pub total_penalty: f64,
}

impl RouteExplanation {
    /// Remaps `top_stretches[].from/to` from raw joined coordinate indices to
    /// simplified geometry indices.
    pub fn remap_spans(&mut self, at: &[usize]) {
        if at.is_empty() {
            return;
        }
        let last = at.len() - 1;
        for s in &mut self.top_stretches {
            s.from = at[s.from.min(last)];
            s.to = at[s.to.min(last)];
        }
    }
}

/// Exact logarithmic-mean (LMDI) decomposition of `priority_delta = secs / pr - secs`
/// across multiplicative factors `f_i` whose product equals `pr`.
fn decompose_priority(secs: f64, f: [f64; 7]) -> [f64; 7] {
    if secs <= 0.0 {
        return [0.0; 7];
    }
    let mut pr = 1.0f64;
    let mut logs = [0.0f64; 7];
    for i in 0..7 {
        let fi = if f[i].is_finite() && f[i] > 0.0 { f[i] } else { 1.0 };
        pr *= fi;
        logs[i] = -fi.ln();
    }
    let total_log: f64 = logs.iter().sum();
    let delta = secs / pr - secs;
    if total_log.abs() > 1e-6 {
        let scale = delta / total_log;
        std::array::from_fn(|i| logs[i] * scale)
    } else {
        std::array::from_fn(|i| secs * logs[i])
    }
}

/// Splits `Metric::modifier_factors` into `(modifiers_factor, hills_factor)` so
/// rider settings (`newRider`, `cargo`, `preferAlleys`) and `hills` report separately.
fn split_modifier_and_hill_factors<W: WayView>(
    m: &Metric,
    de: u32,
    way: u32,
    wi: W,
    protected: bool,
    car_free: bool,
    facility: Option<&graph::FacilityFacts>,
) -> (f64, f64) {
    let (g, p, d) = (m.g, &m.p, &m.decided);
    if !d.modifiers {
        return (1.0, 1.0);
    }
    let (rc, ms) = if protected {
        (RoadClass::Cycleway, f32::INFINITY)
    } else {
        (wi.rc(), wi.maxspeed(de & 1 == 1).unwrap_or(f32::INFINITY))
    };
    let (_, _, slope, steepest) = g.climb(de);
    let rough = || match facility {
        Some(f) => d.rough.get(g, f.surface),
        None => g.way_is_rough_baked(way).unwrap_or_else(|| d.rough.get(g, g.way_surface(way))),
    };
    let width = facility.map_or(wi.max_width(), |f| f.max_width);
    let mut mod_pr = 1.0f64;
    if p.new_rider && !p.alleycat && !car_free && rc == RoadClass::Secondary {
        mod_pr *= f64::from(p.new_rider_secondary);
    }
    if p.prefer_alleys && !p.alleycat && wi.has3(graph::W3_ALLEY) {
        mod_pr *= f64::from(p.alley_factor);
    }
    if p.cargo && !p.alleycat {
        if rc == RoadClass::Steps {
            mod_pr *= 0.01;
        }
        if width != graph::NO_WIDTH && width < 20 {
            mod_pr *= 0.1;
        }
        if rc == RoadClass::Cycleway {
            mod_pr *= 2.2;
        }
        if wi.bike_net() != 0 {
            mod_pr *= 1.9;
        }
        if slope > 4.0 {
            mod_pr *= 0.3;
        }
        if slope > 2.0 {
            mod_pr *= 0.6;
        }
        if rc == RoadClass::Residential && ms <= 30.0 {
            mod_pr *= 1.6;
        }
        if !car_free && (rc == RoadClass::Primary || (ms > 50.0 && ms < 150.0)) {
            mod_pr *= 0.2;
        }
        if rough() {
            mod_pr *= 0.3;
        }
    }
    let mut hill_pr = 1.0f64;
    let f = &d.hill;
    match d.hills {
        Hills::Avoid => {
            if slope > 6.0 {
                hill_pr *= f64::from(f[0]);
            }
            if slope > 4.0 {
                hill_pr *= f64::from(f[1]);
            }
            if slope <= 2.0 {
                hill_pr *= f64::from(f[2]);
            }
            if matches!(rc, RoadClass::Residential | RoadClass::Cycleway) {
                hill_pr *= f64::from(f[3]);
            }
        }
        Hills::Seek => {
            if slope > 6.0 {
                hill_pr *= f64::from(f[0]);
            }
            if slope > 4.0 {
                hill_pr *= f64::from(f[1]);
            }
            if slope > 2.0 {
                hill_pr *= f64::from(f[2]);
            }
            if (-1.0..=1.0).contains(&slope) {
                hill_pr *= f64::from(f[3]);
            }
            if steepest > 10.0 {
                hill_pr *= f64::from(f[4]);
            }
            if rc == RoadClass::Cycleway || wi.bike_net() != 0 {
                hill_pr *= f64::from(f[5]);
            }
            if rough() {
                hill_pr *= f64::from(f[6]);
            }
            if rc == RoadClass::Residential {
                hill_pr *= f64::from(f[7]);
            }
        }
        Hills::Any | Hills::Other => {}
    }
    (mod_pr, hill_pr)
}

/// Evaluates the exact cost-factor decomposition for one piece (excluding junction turns).
fn piece_edge_factors(m: &Metric, de: u32, len: f64, phys_secs: f64, frac: f64, side: Option<u8>) -> (f64, CostFactors) {
    let g = m.g;
    let p = &m.p;
    let d = &m.decided;
    let e = (de >> 1) as usize;
    let way = g.edge_way(e);
    let mut out = CostFactors::default();
    if len <= 0.0 && phys_secs <= 0.0 {
        return (0.0, out);
    }

    let detour_cost = len * f64::from(p.distance_influence) / 1000.0;
    out.detour = detour_cost;

    if m.is_car() {
        let Some(c) = g.car_ways.get(way as usize) else {
            return (phys_secs, out);
        };
        let rc = g.way_rc_of(de);
        let extra = match rc {
            RoadClass::Motorway => f64::from(p.car_motorway_extra),
            RoadClass::Trunk => f64::from(p.car_trunk_extra),
            _ => 0.0,
        };
        let base_with_extra = phys_secs + phys_secs * extra;
        let f_rc = if d.class_dials { f64::from(p.class_dials[rc as usize]) } else { 1.0 };
        let mut f_mod = 1.0f64;
        if c.flags & crate::car::CAR_TOLL != 0 {
            f_mod *= f64::from(p.car_toll_priority);
        }
        if c.flags & crate::car::CAR_FERRY != 0 {
            f_mod *= f64::from(p.car_ferry_priority);
        }
        // Decompose priority on `base_with_extra`, plus `phys_secs * extra` into `road_class`.
        let [c_rc, _, _, _, c_mod, _, _] = decompose_priority(base_with_extra, [f_rc, 1.0, 1.0, 1.0, f_mod, 1.0, 1.0]);
        out.road_class = phys_secs * extra + c_rc;
        out.modifiers = c_mod;
        if d.hills == Hills::Avoid && p.hills_strength > 0.0 {
            out.hills = f64::from(g.climb(de).0.max(0.0) * p.hills_strength) * frac;
        }
        let avoid_cost = f64::from(m.overlay_penalty(de >> 1)) * frac;
        out.avoid = avoid_cost;
        let gen_cost = phys_secs + out.sum();
        return (gen_cost, out);
    }

    // Rider (bike or walk): resolve effective way view matching `Metric::weight`
    // (only open private ways when base weight is INF; only apply behind-gates
    // liberty when base weight is finite).
    let own = g.way_hot(way);
    let base_unusable = !m.compute(de).0.is_finite();
    let mut wi = if base_unusable { m.opened_way(de).unwrap_or(own) } else { own };
    if !base_unusable
        && m.is_alleycat_view()
        && let Some(view) = m.rider_view()
        && crate::rider_ends::in_bike_area(g, de >> 1)
        && crate::rider_ends::area_of(g, de >> 1, false).is_some_and(|a| !view.admits(a))
    {
        wi.flags3 |= graph::W3_PRIVATE;
    }

    let (f_rc, f_infra, f_busy, f_hills, f_mod, f_area, f_char) = if p.foot {
        let gp = f64::from(foot_priority_of(&wi, de));
        let rules_f = f64::from(match d.rules {
            Rules::DirectWalk => walk_direct_streets(&own),
            Rules::LocalWalk => walk_calm_streets(g, de, &own, p.quiet_unmarked_crossings),
            Rules::ExploreWalk => walk_explore_streets(g, de, &own, p.quiet_unmarked_crossings),
            _ => 1.0,
        });
        let sidewalk_f = if wi.has2(graph::W2_SIDEWALK) { f64::from(p.sidewalk_factor) } else { 1.0 };
        let dial_f = if d.class_dials {
            f64::from(p.class_dials[class_dial_index_view(&wi, false)])
        } else {
            1.0
        };
        let area = g.area(e);
        let f_busy = if area & graph::AREA_BUSY != 0 {
            if p.beside_busy_factor == p.vibrant_busy_factor {
                f64::from(p.beside_busy_factor)
            } else if walk_is_vibrant_busy(g, e, p) {
                f64::from(p.vibrant_busy_factor)
            } else {
                f64::from(p.beside_busy_factor)
            }
        } else {
            1.0
        };
        let mut f_area = f64::from(sight_priority(area, p.sight_factor));
        if area & graph::AREA_PARK != 0 {
            f_area *= f64::from(p.park_factor);
        }
        let f_char = f64::from(m.char_priority(e));
        let mut f_mod = 1.0f64;
        if p.step_free {
            let rough = g.way_is_rough_baked(way).unwrap_or_else(|| d.rough.get(g, g.way_surface(way)));
            f_mod *= f64::from(step_free_priority(g, de, &own, rough));
        }
        let (mod_f, hill_f) = split_modifier_and_hill_factors(m, de, way, &own, false, false, None);
        f_mod *= mod_f;
        (gp * rules_f * sidewalk_f * dial_f, 1.0, f_busy, hill_f, f_mod, f_area, f_char)
    } else {
        let way_flags = g.way_flag_bits(way);
        let car_free = way_flags & graph::WF_CAR_FREE != 0;
        let protected = m.protected_on(&own, de);
        let (gp, pushing) = if p.alleycat {
            courier_priority_of(&wi, de, p)
        } else {
            bike_priority_of(&wi, de, if protected { kinds::TRACK_PRIORITY } else { 0.0 })
        };
        let rules_f = f64::from(match d.rules {
            Rules::ReferenceCalm => reference_calm_streets(&own, de),
            Rules::Safer => calm_streets(de, &own, protected, way_flags),
            Rules::Direct => direct_streets(&own, de),
            Rules::Explore => explore_streets(&own, way_flags),
            _ => 1.0,
        });
        let dial_f = if d.class_dials {
            f64::from(p.class_dials[class_dial_index_view(&wi, protected)])
        } else {
            1.0
        };
        let fast_f = if p.fast_road_factor != 1.0 && !protected && !car_free && wi.rc() != RoadClass::Cycleway && fast_road(&wi, de) {
            f64::from(p.fast_road_factor)
        } else {
            1.0
        };
        let wide_tertiary_f = if p.wide_tertiary_factor != 1.0 && !protected && !car_free && own.rc() == RoadClass::Tertiary && own.lanes() >= 4 {
            f64::from(p.wide_tertiary_factor)
        } else {
            1.0
        };
        let footway_f = if matches!(
            wi.rc(),
            RoadClass::Footway | RoadClass::Pedestrian | RoadClass::Path | RoadClass::Steps | RoadClass::Platform
        ) && wi.infra_best() != kinds::INFRA_PATH
        {
            f64::from(p.footway_factor)
        } else {
            1.0
        };
        let core_pr = f64::from(gp) * rules_f * dial_f;
        let inf = own.infra_for(de & 1 == 1);
        let (f_rc, f_infra) =
            if wi.rc() == RoadClass::Cycleway || inf == kinds::INFRA_PATH || (protected && core_pr >= 1.0) || (inf == kinds::INFRA_PAINT && core_pr > 1.0) {
                (fast_f * wide_tertiary_f * footway_f, core_pr)
            } else {
                (core_pr * fast_f * wide_tertiary_f * footway_f, 1.0)
            };

        let f_busy = match if protected { kinds::QUIET } else { own.level() } {
            kinds::BUSY => {
                let mut b = f64::from(p.busy_factor);
                if p.busy_grade != 1.0 {
                    let speed = if de & 1 == 0 { wi.maxspeed_fwd() } else { wi.maxspeed_bwd() };
                    let severity = (kinds::traffic_points(wi.rc(), Some(speed), Some(wi.lanes())) - 2.0).max(0.0);
                    b *= f64::from(d.busy_grade(p, severity));
                }
                b
            }
            kinds::MODERATE => f64::from(p.moderate_factor),
            _ => 1.0,
        };

        let facility = if pushing { None } else { g.facility_of(way, own.infra(), de) };
        let (f_mod, f_hills) = split_modifier_and_hill_factors(m, de, way, &own, protected, car_free, facility);

        let mut f_area = 1.0f64;
        if d.areas {
            let area = g.area(e);
            if area & graph::AREA_PARK != 0 {
                f_area *= f64::from(p.park_factor);
            }
            f_area *= f64::from(sight_priority(area, p.sight_factor));
        }
        let f_char = f64::from(m.char_priority(e));

        (f_rc, f_infra, f_busy, f_hills, f_mod, f_area, f_char)
    };

    let [c_rc, c_infra, c_busy, c_hills, c_mod, c_area, c_char] = decompose_priority(phys_secs, [f_rc, f_infra, f_busy, f_hills, f_mod, f_area, f_char]);
    out.road_class = c_rc;
    out.infra = c_infra;
    out.busyness = c_busy;
    out.hills = c_hills;
    out.modifiers = c_mod;
    out.parks_and_vibrant = c_area;
    out.character = c_char;

    let avoid_cost = f64::from(m.overlay_penalty(de >> 1)) * frac;
    out.avoid = avoid_cost;
    let pre_side_w = phys_secs + out.sum();
    if let Some(s) = side {
        let sf = f64::from(sides::factor(m, de, s));
        if sf != 1.0 {
            out.modifiers += pre_side_w * (sf - 1.0);
        }
    }

    let gen_cost = phys_secs + out.sum();
    (gen_cost, out)
}

/// Explain a single-leg route under its active `Metric`.
pub fn explain_route(g: &Graph, m: &Metric, route: &Route) -> RouteExplanation {
    explain_legs(&[(g, m, route)])
}

/// Explain a multi-leg route under each leg's active `Metric`.
pub fn explain_legs(legs: &[(&Graph, &Metric<'_>, &Route)]) -> RouteExplanation {
    struct StretchAcc {
        street: String,
        road_class: &'static str,
        traffic: &'static str,
        infra: &'static str,
        from: usize,
        to: usize,
        distance: f64,
        duration: f64,
        generalized_cost: f64,
        factors: CostFactors,
    }

    let mut total_phys = 0.0f64;
    let mut total_gen = 0.0f64;
    let mut total_factors = CostFactors::default();
    let mut stretches: Vec<StretchAcc> = Vec::new();
    let mut coord_count = 0usize;
    let mut last_coord: Option<[f64; 2]> = None;

    for &(g, base_m, r) in legs {
        let same_point = last_coord.zip(r.coords.first()).is_some_and(|(a, &b)| a == b);
        if let (Some(prev), Some(&start)) = (last_coord, r.coords.first())
            && !same_point
        {
            // Cross-map snap gap (walking connector <= 50 m), matching `shape.rs`.
            let gap_s = graph::haversine(prev, start) / 1.4;
            total_phys += gap_s;
            total_gen += gap_s;
        }
        let skip = usize::from(same_point);
        let offset = coord_count.saturating_sub(skip);
        coord_count += r.coords.len().saturating_sub(skip);
        if let Some(&c) = r.coords.last() {
            last_coord = Some(c);
        }

        // Materialize leg-local `car-fewer-turns` turn pricing matching `Search::drive`.
        let drive_leg;
        let m = if base_m.is_car() && base_m.p.car_turn_per_km > 0.0 && r.coords.len() >= 2 {
            drive_leg = base_m.for_drive_leg(graph::haversine(r.coords[0], *r.coords.last().unwrap()));
            &drive_leg
        } else {
            base_m
        };

        let n = r.pieces.len();
        let sided = m.sided() && r.sides.len() == n;
        for (i, piece) in r.pieces.iter().enumerate() {
            let full = f64::from(g.edge_len((piece.de >> 1) as usize));
            let frac = if i == 0 || i + 1 == n {
                if full > 0.0 { (piece.len / full).clamp(0.0, 1.0) } else { 0.0 }
            } else {
                1.0
            };

            // For cars, `route::assemble` adds physical `car_turn_seconds` to `pieces[i].secs`
            // for `i > 0`. Separate out the edge driving time for priority decomposition while
            // keeping full `piece.secs` as physical duration.
            let car_turn_phys = if m.is_car() && i > 0 {
                let t = f64::from(m.car_turn_seconds(r.pieces[i - 1].de, piece.de));
                if t.is_finite() { t } else { 0.0 }
            } else {
                0.0
            };
            let edge_phys = (piece.secs - car_turn_phys).max(0.0);

            let side = sided.then(|| r.sides[i]);
            let (mut piece_gen, mut piece_factors) = piece_edge_factors(m, piece.de, piece.len, edge_phys, frac, side);
            piece_gen += car_turn_phys;

            if i > 0 {
                let prev_de = r.pieces[i - 1].de;
                let (turn_angle, crossing_cost) = if sided {
                    let s_in = r.sides[i - 1];
                    let s_out = r.sides[i];
                    if s_in == sides::UNSIDED && s_out == sides::UNSIDED {
                        m.explain_turn_split(prev_de, piece.de)
                    } else {
                        (0.0, f64::from(sides::turn_cost(g, m, prev_de, s_in, piece.de, s_out)))
                    }
                } else {
                    m.explain_turn_split(prev_de, piece.de)
                };
                piece_factors.turns += turn_angle;
                piece_factors.crossings += crossing_cost;
                piece_gen += turn_angle + crossing_cost;
            }

            let piece_phys = edge_phys + car_turn_phys;
            total_phys += piece_phys;
            total_gen += piece_gen;
            total_factors.add(&piece_factors);

            if piece.len < 0.01 && (piece_gen - piece_phys).abs() < 0.01 {
                continue;
            }

            let w = g.way_of(piece.de);
            let road_class = if w.has(graph::W_FERRY) { "ferry" } else { w.rc().name() };
            let lv = traffic_level_of(g, m, &w, piece.de);
            let traffic = LEVELS[lv as usize];
            let infra = if m.is_car() {
                ""
            } else {
                kinds::INFRA_NAMES[w.infra_for(piece.de & 1 == 1) as usize]
            };
            let name_id = if w.name != 0 {
                w.name
            } else {
                g.path_name(piece.de >> 1).map_or(0, |pn| pn.beside)
            };
            let street = g.name(name_id);
            let a = offset + r.piece_first[i];
            let b = a + piece.pts.len().saturating_sub(1);

            if let Some(last) = stretches.last_mut()
                && last.street == street
                && last.road_class == road_class
                && last.traffic == traffic
                && last.infra == infra
                && last.to == a
            {
                last.to = b;
                last.distance += piece.len;
                last.duration += piece_phys;
                last.generalized_cost += piece_gen;
                last.factors.add(&piece_factors);
            } else {
                stretches.push(StretchAcc {
                    street: street.to_string(),
                    road_class,
                    traffic,
                    infra,
                    from: a,
                    to: b,
                    distance: piece.len,
                    duration: piece_phys,
                    generalized_cost: piece_gen,
                    factors: piece_factors,
                });
            }
        }
    }

    let mut top: Vec<ExplainedStretch> = stretches
        .into_iter()
        .filter_map(|s| {
            let penalty = s.generalized_cost - s.duration;
            if penalty <= 0.05 {
                return None;
            }
            Some(ExplainedStretch {
                distance: tenth(s.distance),
                duration: tenth(s.duration),
                from: s.from,
                generalized_cost: tenth(s.generalized_cost),
                infra: s.infra.to_string(),
                penalty_seconds: tenth(penalty),
                primary_factor: s.factors.primary_penalty_factor().to_string(),
                road_class: s.road_class.to_string(),
                street: s.street,
                to: s.to,
                traffic: s.traffic.to_string(),
            })
        })
        .collect();
    top.sort_by(|a, b| b.penalty_seconds.total_cmp(&a.penalty_seconds).then(a.from.cmp(&b.from)));
    top.truncate(MAX_TOP_STRETCHES);

    let phys_dm = (total_phys * 10.0).round() as i64;
    let gen_dm = (total_gen * 10.0).round() as i64;
    let pen_dm = gen_dm - phys_dm;
    let physical_duration = phys_dm as f64 / 10.0 + 0.0;
    let generalized_cost = gen_dm as f64 / 10.0 + 0.0;
    let total_penalty = pen_dm as f64 / 10.0 + 0.0;
    let factors = total_factors.rounded_to_target(pen_dm);

    RouteExplanation {
        factors,
        generalized_cost,
        physical_duration,
        top_stretches: top,
        total_penalty,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{Overlay, Params};
    use crate::route;
    use crate::search::Search;
    use crate::test_support::{Network, at};
    use std::sync::Arc;

    fn attach_strings(g: &mut Graph, strings: &[&str]) {
        let mut offsets = Vec::with_capacity(strings.len() + 1);
        let mut bytes = Vec::new();
        offsets.push(0u32);
        for s in strings {
            bytes.extend_from_slice(s.as_bytes());
            offsets.push(bytes.len() as u32);
        }
        g.str_offsets = Box::leak(offsets.into_boxed_slice());
        g.str_bytes = Box::leak(bytes.into_boxed_slice());
    }

    #[test]
    fn explanation_reconciles_against_route_weight_and_identifies_busy_and_avoid_penalties() {
        let nodes = [[0, 0], [5000, 0], [10_000, 0], [10_000, 5000]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.level = kinds::QUIET;
            e.way.road_class = RoadClass::Residential as u8;
        }
        {
            let e = net.edge(1, 2);
            e.way.name = 2;
            e.way.level = kinds::BUSY;
            e.way.road_class = RoadClass::Primary as u8;
            e.way.lanes = 4;
            e.way.maxspeed_fwd = 65.0;
            e.way.maxspeed_bwd = 65.0;
        }
        {
            let e = net.edge(2, 3);
            e.way.name = 3;
            e.way.level = kinds::QUIET;
            e.way.road_class = RoadClass::Cycleway as u8;
            e.way.infra = kinds::INFRA_PATH;
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Quiet Ln", "Grand Blvd", "Park Path"]);
        let base_m = Metric::new(&g, Params::builtin("safer", None).unwrap());
        let overlay = Arc::new(Overlay::new(vec![(1, 90.0)]));
        let m = base_m.with_overlay(overlay);
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 2, 1.0);
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        let r = route::assemble(&g, &m, &found, &src, &dst);

        let exp = explain_route(&g, &m, &r);

        // Generalized cost matches actual search weight closely.
        assert!(
            (exp.generalized_cost - f64::from(r.weight)).abs() <= 0.5,
            "generalizedCost {} vs route.weight {}",
            exp.generalized_cost,
            r.weight
        );
        // Physical duration matches route.time.
        assert!((exp.physical_duration - r.time).abs() <= 0.2);
        // Exact tenth reconciliation: physicalDuration + sum(factors) == generalizedCost.
        assert!(
            (exp.factors.sum() - exp.total_penalty).abs() < 1e-9,
            "exact tenth reconciliation failed: factors sum {} vs total_penalty {}",
            exp.factors.sum(),
            exp.total_penalty
        );
        assert!(
            ((exp.physical_duration + exp.factors.sum()) - exp.generalized_cost).abs() < 1e-9,
            "physical + factors != generalizedCost"
        );
        // Busy street, avoid penalty, detour, and turn are all reflected.
        assert!(exp.factors.busyness > 0.0, "busyness: {:?}", exp.factors);
        assert!((exp.factors.avoid - 90.0).abs() <= 0.2, "avoid: {:?}", exp.factors);
        assert!(exp.factors.detour > 0.0, "detour: {:?}", exp.factors);
        assert!(exp.factors.turns > 0.0, "turns: {:?}", exp.factors);
        assert!(!exp.top_stretches.is_empty());
        assert_eq!(exp.top_stretches[0].street, "Grand Blvd");
    }

    #[test]
    fn primary_penalty_factor_breaks_ties_in_priority_order() {
        let f = CostFactors {
            busyness: 10.0,
            turns: 10.0,
            detour: 10.0,
            ..CostFactors::default()
        };
        assert_eq!(f.primary_penalty_factor(), "busyness");
        let f2 = CostFactors {
            crossings: 5.0,
            road_class: 5.0,
            ..CostFactors::default()
        };
        assert_eq!(f2.primary_penalty_factor(), "crossings");
    }

    #[test]
    fn explain_reconciles_car_fewer_turns_sided_walk_avoid_and_scofflaw_rider_ends() {
        // 1. car/fewer-turns with a 3-way 90-degree junction: must report positive `factors.turns`
        //    and match `route.weight` using leg-local `for_drive_leg`.
        {
            let nodes = [[0, 0], [100_000, 0], [100_000, 100_000], [200_000, 0]];
            let mut net = Network::new(&nodes);
            net.edge(0, 1).way.road_class = RoadClass::Secondary as u8;
            net.edge(1, 2).way.road_class = RoadClass::Secondary as u8;
            net.edge(1, 3).way.road_class = RoadClass::Secondary as u8;
            let mut g = net.build();
            g.car_ways = Box::leak(
                vec![
                    crate::car::CarWay {
                        fwd: 50,
                        bwd: 50,
                        flags: 0,
                        _pad: 0,
                    };
                    3
                ]
                .into_boxed_slice(),
            );
            let m = Metric::new(&g, Params::builtin("car-fewer-turns", None).unwrap());
            let src = at(&g, 0, 0.0);
            let dst = at(&g, 1, 1.0);
            let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
            let r = route::assemble(&g, &m, &found, &src, &dst);
            let exp = explain_route(&g, &m, &r);
            assert!(exp.factors.turns > 0.0, "car/fewer-turns must report turn penalty: {exp:?}");
            assert!(
                (exp.generalized_cost - f64::from(r.weight)).abs() <= 0.3,
                "car/fewer-turns generalizedCost {} != route.weight {}",
                exp.generalized_cost,
                r.weight
            );
            assert!((exp.factors.sum() - exp.total_penalty).abs() < 1e-9);
        }

        // 2. walk/chill with sides=true, absent sidewalk, and avoid overlay:
        //    absent_side_factor scales (base + avoid), matching `route.weight`.
        {
            let nodes = [[0, 0], [50_000, 0]];
            let mut net = Network::new(&nodes);
            {
                let e = net.edge(0, 1);
                e.way.road_class = RoadClass::Secondary as u8;
                e.way.level = kinds::BUSY;
            }
            let mut g = net.build();
            // Both sides explicitly absent: bits 0..2 = 2 (left absent), bits 2..4 = 2 (right absent) => 0b1010 = 10.
            g.way_sides = Box::leak(vec![0b0000_1010u8].into_boxed_slice());
            let base_m = Metric::new(&g, Params::builtin("walk-chill", None).unwrap());
            let m = base_m.with_overlay(Arc::new(Overlay::new(vec![(0, 100.0)])));
            let src = at(&g, 0, 0.0);
            let dst = at(&g, 0, 1.0);
            let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
            let r = route::assemble(&g, &m, &found, &src, &dst);
            assert!(!r.sides.is_empty());
            let exp = explain_route(&g, &m, &r);
            assert!(
                (exp.generalized_cost - f64::from(r.weight)).abs() <= 0.3,
                "sided walk+avoid generalizedCost {} != route.weight {}",
                exp.generalized_cost,
                r.weight
            );
            assert!((exp.factors.avoid - 100.0).abs() <= 0.2);
            assert!(exp.factors.modifiers > 40.0, "absent sidewalk scales base+avoid: {exp:?}");
            assert!((exp.factors.sum() - exp.total_penalty).abs() < 1e-9);
        }

        // 3. bike/scofflaw with a rider_ends view on a private street in its own area
        //    vs another area (verifying base_unusable gating matches Metric::weight).
        {
            let nodes = [[0, 0], [50_000, 0]];
            let mut net = Network::new(&nodes);
            {
                let e = net.edge(0, 1);
                e.way.flags = 0; // closed publicly
                e.way.flags3 = graph::W3_PRIVATE;
            }
            let mut g = net.build();
            g.rider_ways = Box::leak(
                vec![crate::rider_ends::RiderWay {
                    way: 0,
                    bike_priority: 1.0,
                    modes: crate::rider_ends::RIDER_BIKE,
                    flags: graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD,
                    foot: graph::FOOT_FWD | graph::FOOT_BWD,
                    foot_priority: 10,
                    flags3: graph::W3_PRIVATE,
                    _pad: [0; 3],
                }]
                .into_boxed_slice(),
            );
            g.bike_ends = Box::leak(vec![[0u32, 1u32]].into_boxed_slice());
            g.rider_end_bits = Box::leak(vec![1u32, 0u32].into_boxed_slice());
            let base_m = Metric::new(&g, Params::builtin("scofflaw", None).unwrap());
            let view = crate::rider_ends::View::leg(&base_m, 0, 0);
            let m = base_m.with_rider_view(view);
            let src = at(&g, 0, 0.0);
            let dst = at(&g, 0, 1.0);
            let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
            let r = route::assemble(&g, &m, &found, &src, &dst);
            let exp = explain_route(&g, &m, &r);
            assert!(
                (exp.generalized_cost - f64::from(r.weight)).abs() <= 0.3,
                "scofflaw rider_ends generalizedCost {} != route.weight {}",
                exp.generalized_cost,
                r.weight
            );
            assert!((exp.factors.sum() - exp.total_penalty).abs() < 1e-9);
        }
    }

    #[test]
    fn explain_reconciles_character_factor_with_lmdi() {
        use crate::graph::{AREA_PARK, CH_NIGHTLIFE, CH_VIBRANT};
        use crate::test_support::attach_character;

        let nodes = [[0, 0], [10_000, 0], [20_000, 0]];
        let mut net = Network::new(&nodes);
        {
            let e = net.edge(0, 1);
            e.way.name = 1;
            e.way.road_class = RoadClass::Residential as u8;
            e.area = AREA_PARK;
        }
        {
            let e = net.edge(1, 2);
            e.way.name = 2;
            e.way.road_class = RoadClass::Residential as u8;
        }
        let mut g = net.build();
        attach_strings(&mut g, &["", "Vibrant Row", "Quiet Way"]);
        attach_character(&mut g, &["vibrant", "nightlife"], &[(0, &[15, 12]), (1, &[0, 15])]);

        // Positive boost on vibrant, negative avoidance on nightlife.
        let mut p = Params::builtin("explore", None).unwrap();
        p.char_factors[CH_VIBRANT] = 2.5;
        p.char_factors[CH_NIGHTLIFE] = 0.25;
        let m = Metric::new(&g, p);
        let src = at(&g, 0, 0.0);
        let dst = at(&g, 1, 1.0);
        let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
        let r = route::assemble(&g, &m, &found, &src, &dst);
        let exp = explain_route(&g, &m, &r);

        assert!(
            (exp.generalized_cost - f64::from(r.weight)).abs() <= 0.2,
            "generalizedCost {} != route.weight {}",
            exp.generalized_cost,
            r.weight
        );
        assert!(
            (exp.physical_duration + exp.factors.sum() - exp.generalized_cost).abs() <= 0.1,
            "LMDI reconciliation failed: dur={} + sum={} != cost={} (factors={:?})",
            exp.physical_duration,
            exp.factors.sum(),
            exp.generalized_cost,
            exp.factors
        );
        // Edge 1 has strong nightlife avoidance (`0.25`), so overall character factor is non-zero.
        assert!(exp.factors.character.abs() > 1.0, "expected non-zero character LMDI factor: {:?}", exp.factors);
        assert!(exp.factors.parks_and_vibrant < 0.0, "park bonus should stay negative: {:?}", exp.factors);
    }

    #[test]
    fn explain_reconciles_character_factor_with_tod_weights() {
        use crate::cost::tod_weights_for_local_time_quantized;
        use crate::graph::{CH_NIGHTLIFE, CH_VIBRANT, CH_WATERFRONT};
        use crate::test_support::attach_character_with_tod;

        let nodes = [[0, 0], [10_000, 0], [20_000, 0]];
        let mut net = Network::new(&nodes);
        net.edge(0, 1).way.name = 1;
        net.edge(1, 2).way.name = 2;
        let mut g = net.build();
        attach_strings(&mut g, &["", "Late Row", "Riverfront"]);
        attach_character_with_tod(
            &mut g,
            &["vibrant", "nightlife", "waterfront"],
            &[(0, &[15, 15, 0]), (1, &[0, 0, 15])],
            &[(0, [1, 3, 12, 15]), (1, [0, 0, 0, 0])],
        );

        let mut p_morning = Params::builtin("explore", None).unwrap();
        p_morning.char_factors[CH_VIBRANT] = 2.0;
        p_morning.char_factors[CH_NIGHTLIFE] = 3.0;
        p_morning.char_factors[CH_WATERFRONT] = 2.5;
        p_morning.char_tod_weights = Some(tod_weights_for_local_time_quantized(9, 0));

        let mut p_late = p_morning.clone();
        p_late.char_tod_weights = Some(tod_weights_for_local_time_quantized(23, 30));

        let (src, dst) = (at(&g, 0, 0.0), at(&g, 1, 1.0));
        let mut char_factors_seen = Vec::new();
        for p in [p_morning, p_late] {
            let m = Metric::new(&g, p);
            let found = Search::new(&g).route(&g, &m, &src, &dst).unwrap();
            let r = route::assemble(&g, &m, &found, &src, &dst);
            let exp = explain_route(&g, &m, &r);
            assert!(
                (exp.generalized_cost - f64::from(r.weight)).abs() <= 0.2,
                "generalizedCost {} != route.weight {}",
                exp.generalized_cost,
                r.weight
            );
            assert!(
                (exp.physical_duration + exp.factors.sum() - exp.generalized_cost).abs() <= 0.1,
                "LMDI reconciliation failed with tod_weights: dur={} + sum={} != cost={}",
                exp.physical_duration,
                exp.factors.sum(),
                exp.generalized_cost
            );
            char_factors_seen.push(exp.factors.character);
        }
        // Late-night character bonus on Late Row is stronger (more negative) than at 09:00.
        assert!(
            char_factors_seen[1] < char_factors_seen[0] - 1.0,
            "expected stronger late-night bonus than morning: {char_factors_seen:?}"
        );
    }
}
