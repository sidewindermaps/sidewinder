//! Applied cost metrics (`Metric`), overlays, turn/crossing evaluation, and fast paged readers.

use super::nearby::{bit, nearby_signals, nearby_stops};
use super::params::{INF, Params, min_weight_per_m};
use super::rules::{
    BikeSpeedArgs, Liberty, WayView, across_traffic, angle_delta, bearing_delta, bike_priority_of, bike_speed, calm_streets, class_dial_index_view,
    courier_priority_of, crosses_busy_line, direct_streets, explore_streets, fast_road, foot_priority_of, foot_speed, liberties, liberties_of_view,
    reference_calm_streets, sight_priority, step_free_priority, vibrant_flag, walk_area_priority, walk_calm_streets, walk_direct_streets, walk_explore_streets,
};
use crate::graph::{self, Graph};
use crate::kinds::{self, RoadClass};
use rayon::prelude::*;
use std::sync::Arc;

/// Graphs up to this many stretches get cached metrics by default (Missouri has 2.4 M, the US about 80 M).
pub const CACHE_MAX_EDGES: usize = 30_000_000;

/// Dominating base Turn-Table CCH attached to a penalty-only `Metric` for
/// exact zero-touch optimality certification (`cost::exact_dominance`).
pub struct CertifyingTurnTable<'g> {
    pub table: Arc<crate::hierarchy::TurnTable>,
    pub base: Metric<'g>,
}

/// A model applied to a graph: what each direction of each stretch costs.
/// Weights are worked out as the search goes (`lazy`), or all at once and
/// kept (`cached`, 4 bytes per direction: about 640 MB for the whole US),
/// where a region is busy enough to want the speed.
#[derive(Clone)]
pub struct Metric<'g> {
    pub g: &'g Graph,
    pub p: Params,
    pub(super) cache: Option<Arc<[f32]>>,
    /// A lazy metric's base weights and times, kept in a shared, bounded
    /// pool as they're worked out: `compute`'s own, which read only
    /// `p` fields nothing changes afterwards (as `decided`'s).
    paged: Option<crate::weight_cache::PagedWeights>,
    pub side_source: Option<Arc<dyn crate::search::sides::Source>>,
    pub(super) overlay: Option<Arc<Overlay>>,
    /// Signal proximity for bike crossing costs, shared by every model on the
    /// graph; walks retain their existing rules.
    bike_signals: Arc<Vec<u32>>,
    /// Junctions near an all-way stop, and near an approach stop.
    bike_stops: Arc<(Vec<u32>, Vec<u32>)>,
    /// The least weight a metre can have, for A*'s estimate.
    pub min_per_m: f32,
    /// A customized junction hierarchy's estimate: its potential,
    /// what to divide it by and what to add a metre still to go
    /// (`cost::bound`; measurements may divide by under 1 for weighted A*
    /// on it). Served through `with_potential`.
    pub potential: Option<crate::hierarchy::Estimate>,
    /// Optional second certified hierarchy lower bound for `max(b1, b2)`
    /// guidance on loose custom profiles (`hierarchy::Pool::potentials_among`).
    pub secondary_potential: Option<crate::hierarchy::Estimate>,
    /// Exact public-network turn-table CCH for direct sub-millisecond queries.
    pub turn_table: Option<Arc<crate::hierarchy::TurnTable>>,
    /// Dominating public-network turn-table CCH for exact zero-touch optimality
    /// certification when `self.turn_table` is `None`.
    pub certifying_turn_table: Option<Arc<CertifyingTurnTable<'g>>>,
    /// Symmetric physical-distance CCH sidecar (`SWDIST01`, `<hier>.dist`) providing
    /// true network-distance lower bounds for custom profiles and detour-cap proofs.
    pub dist_potential: Option<Arc<crate::hierarchy::distance::DistancePotentials>>,
    /// The car model (`Params::is_car`), decided once.
    car: bool,
    /// Private streets open to this view (`rider_ends`): a request's
    /// own, never the shared weights. None: today's network.
    ends: Option<Arc<crate::rider_ends::View>>,
    /// The least weight a metre of an opened private street has (cached
    /// metrics on graphs with them), for a view's estimate.
    opened_min_per_m: f32,
    /// A scofflaw view: its weights read the areas of public streets.
    alleycat_view: bool,
    /// What `p` decides for every stretch and turn, worked out once. Code
    /// that changes `p` afterwards changes only fields these don't read
    /// (sides, a sided walk's absent-side factor, a drive's turn prices).
    pub(super) decided: Decided,
    /// Whether any busy or crossing price can be charged (`busy_turns`).
    busy_turns: bool,
}

/// A model's street rules (`Params::rules`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Rules {
    ReferenceCalm,
    Safer,
    Direct,
    Explore,
    DirectWalk,
    LocalWalk,
    ExploreWalk,
    Other,
}

/// A model's hill setting (`Params::hills`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Hills {
    Any,
    Avoid,
    Seek,
    /// Not a setting: no hill rule, but not "any" either.
    Other,
}

/// What a model's `Params` decide for every stretch's weight, decided once
/// for the metric rather than once a stretch.
#[derive(Clone)]
pub(super) struct Decided {
    pub(super) rules: Rules,
    pub(super) hills: Hills,
    /// A rider's setting or the hills' applies (`modifier_factors`).
    pub(super) modifiers: bool,
    /// Some road type's dial isn't 1 (multiplying by 1 changes nothing).
    pub(super) class_dials: bool,
    /// A park or sight changes a ride's priority.
    pub(super) areas: bool,
    /// Any street-character channel (including `vibrant_factor`) is non-neutral.
    pub(super) character: bool,
    /// Resolved `(slot, ln(factor))` for positive character channels (`factor > 1.0`).
    char_pos: Vec<(u8, f64)>,
    /// Resolved `(slot, factor)` for avoidance character channels (`factor < 1.0`).
    char_neg: Vec<(u8, f64)>,
    /// Effective positive character boost ceiling (`<= 5.0`).
    char_cap: f64,
    /// Slot index of `CH_WATERFRONT` in `.char` (exempt from time-of-day attenuation).
    waterfront_slot: Option<u8>,
    /// Active time-of-day period weights when both `p.char_tod_weights` and `g.has_tod()` are present.
    char_tod_weights: Option<[f32; 4]>,
    /// Fallback multiplier for `AREA_VIBRANT*` when the graph has no `.char`.
    vibrant_fallback: f32,
    /// The hill rules' factors to the `hills_strength`, in the order
    /// `modifier_factors` applies them.
    pub(super) hill: [f32; 8],
    /// `busy_grade` (clamped) to each half-point severity, 0 to 8.
    busy_grade: [f32; 17],
    /// Rough surface names, learnt as stretches ask.
    pub(super) rough: Arc<RoughNames>,
}

impl Decided {
    pub(super) fn new(g: &Graph, p: &Params) -> Self {
        let rules = match p.rules.as_str() {
            "gh-calm" => Rules::ReferenceCalm,
            "safer" => Rules::Safer,
            "gh-direct" => Rules::Direct,
            "gh-fun" => Rules::Explore,
            "direct-walk" => Rules::DirectWalk,
            "local-walk" => Rules::LocalWalk,
            "explore-walk" => Rules::ExploreWalk,
            _ => Rules::Other,
        };
        let hills = match p.hills.as_str() {
            "any" => Hills::Any,
            "avoid" => Hills::Avoid,
            "seek" => Hills::Seek,
            _ => Hills::Other,
        };
        let k = p.hills_strength;
        let f = |x: f32| x.powf(k);
        let hill = match hills {
            Hills::Avoid => [f(0.4), f(0.7), f(1.3), f(1.2), 1.0, 1.0, 1.0, 1.0],
            Hills::Seek => [f(2.5), f(2.0), f(1.5), f(0.5), f(1.8), f(1.4), f(0.7), f(1.3)],
            _ => [1.0; 8],
        };
        let grade = p.busy_grade.clamp(0.0, 1.0);
        let character = !p.is_car() && (p.uses_character() || p.vibrant_factor != 1.0);
        let char_cap = f64::from(p.char_effective_cap());
        let eff_vib = p.effective_vibrant_factor();
        let vibrant_fallback = if eff_vib > 1.0 { eff_vib.min(p.char_effective_cap()) } else { eff_vib };
        let mut char_pos = Vec::new();
        let mut char_neg = Vec::new();
        let waterfront_slot = g.char_builtin_slot(graph::CH_WATERFRONT).map(|s| s as u8);
        let char_tod_weights = if g.has_tod() { p.char_tod_weights } else { None };
        if character && g.has_character() {
            let mut push_factor = |slot: Option<usize>, factor: f32| {
                let Some(slot) = slot else {
                    return;
                };
                if !factor.is_finite() || factor == 1.0 {
                    return;
                }
                if factor > 1.0 {
                    char_pos.push((slot as u8, f64::from(factor).ln()));
                } else {
                    char_neg.push((slot as u8, f64::from(factor.max(0.0))));
                }
            };
            push_factor(g.char_builtin_slot(graph::CH_VIBRANT), eff_vib);
            for (b, &factor) in p.char_factors.iter().enumerate().skip(1) {
                push_factor(g.char_builtin_slot(b), factor);
            }
            for (name, factor) in &p.custom_char {
                let factor = *factor;
                push_factor(g.char_channel_slot(name), factor);
            }
        }
        Decided {
            rules,
            hills,
            modifiers: p.new_rider || p.cargo || p.prefer_alleys || hills != Hills::Any,
            class_dials: p.class_dials.iter().any(|&d| d != 1.0),
            areas: p.park_factor != 1.0 || p.sight_factor != 1.0,
            character,
            char_pos,
            char_neg,
            char_cap,
            waterfront_slot,
            char_tod_weights,
            vibrant_fallback,
            hill,
            busy_grade: std::array::from_fn(|i| grade.powf(i as f32 * 0.5)),
            rough: Arc::default(),
        }
    }

    /// `busy_grade.clamp(0, 1).powf(severity)`, to the bit: `traffic_points`
    /// moves in half points, so a severity is one of the table's.
    #[inline]
    pub(super) fn busy_grade(&self, p: &Params, severity: f32) -> f32 {
        let half = severity * 2.0;
        if (0.0..=16.0).contains(&half) && half.fract() == 0.0 {
            self.busy_grade[half as usize]
        } else {
            p.busy_grade.clamp(0.0, 1.0).powf(severity)
        }
    }
}

/// Which string ids name a rough surface (`kinds::is_rough`), kept as
/// stretches ask: a graph names few surfaces, so a small direct-mapped table
/// answers nearly every stretch without reading the name. The graph's
/// strings can't change while a metric borrows it.
pub(super) struct RoughNames([std::sync::atomic::AtomicU64; 256]);

impl Default for RoughNames {
    fn default() -> Self {
        RoughNames(std::array::from_fn(|_| std::sync::atomic::AtomicU64::new(0)))
    }
}

impl RoughNames {
    #[inline]
    pub(super) fn get(&self, g: &Graph, id: u32) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        // (id + 1) << 1 | rough; 0 is empty. Each entry is whole, so a race
        // only recomputes.
        let slot = &self.0[(id.wrapping_mul(0x9e37_79b9) >> 24) as usize];
        let key = (u64::from(id) + 1) << 1;
        let kept = slot.load(Relaxed);
        if kept & !1 == key {
            return kept & 1 != 0;
        }
        let rough = kinds::is_rough(g.name(id));
        slot.store(key | u64::from(rough), Relaxed);
        rough
    }
}

/// Sparse nonnegative costs (or hard `INF` exclusions) per physical stretch,
/// shared by request views and detour-cap retries. Both directions pay the same addition.
#[derive(Clone)]
pub struct Overlay {
    penalties: std::collections::HashMap<u32, f32>,
}

impl Overlay {
    pub fn new(penalties: Vec<(u32, f32)>) -> Self {
        Self::with_blocked(penalties, Vec::new())
    }

    /// Creates an overlay with finite nonnegative penalties and hard-blocked
    /// edges whose traversal weight becomes `INF` in both directions.
    pub fn with_blocked(penalties: Vec<(u32, f32)>, blocked: Vec<u32>) -> Self {
        assert!(penalties.iter().all(|(_, p)| p.is_finite() && *p >= 0.0));
        let mut combined = std::collections::HashMap::with_capacity(penalties.len() + blocked.len());
        for (e, p) in penalties.into_iter().filter(|&(_, p)| p > 0.0) {
            let cost = combined.entry(e).or_insert(0.0f32);
            let sum = *cost + p;
            *cost = if sum.is_finite() { sum } else { f32::MAX };
        }
        for e in blocked {
            combined.insert(e, INF);
        }
        Self { penalties: combined }
    }

    /// Combines two overlays, keeping any `INF` hard block and summing finite penalties.
    pub fn merged_overlay(&self, other: &Overlay) -> Self {
        let mut combined = self.penalties.clone();
        for (&e, &p) in &other.penalties {
            match combined.get_mut(&e) {
                Some(cur) if *cur == INF || p == INF => *cur = INF,
                Some(cur) => {
                    let sum = *cur + p;
                    *cur = if sum.is_finite() { sum } else { f32::MAX };
                }
                None => {
                    combined.insert(e, p);
                }
            }
        }
        Self { penalties: combined }
    }

    #[inline]
    pub fn is_blocked(&self, edge: u32) -> bool {
        self.penalties.get(&edge) == Some(&INF)
    }

    #[inline]
    pub(super) fn penalty(&self, edge: u32) -> f32 {
        self.penalties.get(&edge).copied().unwrap_or(0.0)
    }

    /// Creates a new overlay combining all penalties and hard `INF` blocks from
    /// `self` with additional finite nonnegative edge penalties.
    pub fn merged_with(&self, extra_penalties: impl IntoIterator<Item = (u32, f32)>) -> Self {
        let iter = extra_penalties.into_iter();
        let (lo, _) = iter.size_hint();
        let mut combined = self.penalties.clone();
        combined.reserve(lo);
        for (e, p) in iter {
            assert!(p.is_finite() && p >= 0.0);
            if p == 0.0 {
                continue;
            }
            let entry = combined.entry(e).or_insert(0.0f32);
            if *entry != INF {
                let sum = *entry + p;
                *entry = if sum.is_finite() { sum } else { f32::MAX };
            }
        }
        Self { penalties: combined }
    }
}

/// A junction as a ride arriving by `de_in` meets it, read once for every
/// turn out of it (`Metric::turns_from_allowed`).
struct Arrival<'a> {
    de_in: u32,
    v: u32,
    arcs: &'a [u32],
    /// Each arm's heading off ours (`bearing_delta`) and its road's level.
    info: &'a [(f32, u8)],
    /// Per-arm hot flags `[infra, flags, flags2, 0]`.
    arm_flags: &'a [[u8; 4]],
    ring_in: bool,
    protected_in: bool,
    /// The traffic we ride in (`Metric::riding_level`).
    lv_in: u8,
}

#[derive(Clone, Copy)]
struct OutgoingArm {
    index: usize,
    ring: bool,
    protected: bool,
    lv: u8,
}

#[derive(Clone, Copy)]
struct BusyJunctionCtx<'a> {
    v: u32,
    incoming: u32,
    outgoing: u32,
    ring: bool,
    arcs: &'a [u32],
}

/// Whether any busy or crossing price of a turn could be other than +0.0:
/// with none, `busy_price`, `walk_crossing`, `median_crossing` and
/// `busy_junction` all price +0.0, and a turn costs its angle alone.
pub(super) fn busy_turns(p: &Params) -> bool {
    let zero = |x: f32| x.to_bits() == 0;
    // An unlit crossing's +0.0 times a stop's factor stays +0.0.
    let stays = |f: f32| zero(0.0 * f);
    ![
        p.cross_busy,
        p.cross_busy_light,
        p.cross_moderate,
        p.left_across_busy,
        p.left_across_busy_light,
        p.enter_busy,
        p.through_busy,
        p.through_busy_light,
    ]
    .into_iter()
    .all(zero)
        || !stays(p.cross_stop_all_factor)
        || !stays(p.cross_stop_approach_factor)
}

/// A junction as a drive arriving by one direction meets it (`Metric::car_junction`).
struct CarJunction {
    flags: u32,
    /// The wait at a light (once per junction), a stop sign or a give way.
    wait: f32,
    /// Three or more car roads meet here.
    junction: bool,
    ring_in: bool,
    left_hand: bool,
    bearing_in: f64,
    turn: f32,
    oncoming: f32,
}

impl CarJunction {
    /// Closed at a car barrier except for turning back there (as car
    /// islands are built), and at a car ban; otherwise the wait, then a
    /// U-turn's price or OSRM's turn delay where three or more car roads meet.
    ///
    /// With PREFER, fewer-turns' price on top: a real turn, more than
    /// 0.8 radians where three or more car roads meet (the steps' left,
    /// right and sharp turns), or a U-turn, pays car_turn_extra; a slight
    /// bend at such a junction car_bend_extra; going straight on, and a bend
    /// where only the road itself goes on, nothing.
    #[inline]
    fn turn<const PREFER: bool>(&self, m: &Metric, de_in: u32, de_out: u32) -> f32 {
        let g = m.g;
        let back = de_out == de_in ^ 1;
        if self.flags & u32::from(kinds::N_BLOCKS_CAR) != 0 && !back {
            return INF;
        }
        if self.flags & u32::from(kinds::N_CAR_BAN) != 0 && g.car_turn_bans.binary_search(&[de_in, de_out]).is_ok() {
            return INF;
        }
        if back {
            return self.wait + m.p.u_turn + if PREFER { m.p.car_turn_extra } else { 0.0 };
        }
        if !self.junction {
            return self.wait;
        }
        let delta = angle_delta(self.bearing_in, g.bearing_out(de_out));
        // A roundabout only spares the wait across oncoming traffic.
        let across = across_traffic(delta, self.left_hand);
        let ring = across && (self.ring_in || g.way_has_flag_of(de_out, graph::W_ROUNDABOUT));
        let physical = self.wait + crate::car::osrm_turn(delta, self.left_hand, self.turn, self.oncoming, ring);
        if !PREFER {
            return physical;
        }
        let angle = delta.abs().to_radians();
        physical
            + if angle > 0.8 {
                m.p.car_turn_extra
            } else if angle > 0.2 {
                m.p.car_bend_extra
            } else {
                0.0
            }
    }
}

impl<'g> Metric<'g> {
    /// Cached where the graph is small enough, worked out as the search goes beyond that.
    pub fn new(g: &'g Graph, p: Params) -> Metric<'g> {
        if g.n_edges() <= CACHE_MAX_EDGES {
            Metric::cached(g, p)
        } else {
            Metric::lazy(g, p)
        }
    }

    /// Weights worked out as the search goes: nothing kept, any size of graph.
    pub fn lazy(g: &'g Graph, p: Params) -> Metric<'g> {
        let min_per_m = min_weight_per_m(&p);
        let bike_signals = if p.crossing_signal_radius > 0.0 && !p.foot {
            nearby_signals(g, p.crossing_signal_radius)
        } else {
            Arc::new(Vec::new())
        };
        let bike_stops = if (p.cross_stop_all_factor != 1.0 || p.cross_stop_approach_factor != 1.0) && p.crossing_signal_radius > 0.0 && !p.foot {
            nearby_stops(g, p.crossing_signal_radius)
        } else {
            Arc::new((Vec::new(), Vec::new()))
        };
        let car = p.is_car();
        let decided = Decided::new(g, &p);
        let busy_turns = busy_turns(&p);
        Metric {
            decided,
            busy_turns,
            car,
            g,
            p,
            cache: None,
            paged: None,
            side_source: None,
            overlay: None,
            bike_signals,
            bike_stops,
            min_per_m,
            potential: None,
            secondary_potential: None,
            turn_table: None,
            certifying_turn_table: None,
            dist_potential: None,
            ends: None,
            opened_min_per_m: f32::INFINITY,
            alleycat_view: false,
        }
    }

    /// Attach side evidence without changing stretch caches or access.
    pub fn with_side_source(mut self, source: Arc<dyn crate::search::sides::Source>) -> Self {
        self.side_source = Some(source);
        self
    }

    #[inline]
    pub fn sided(&self) -> bool {
        self.p.foot && self.p.sides
    }

    /// A drive's leg of `straight_m` metres, as the crow flies: fewer-turns'
    /// price of a real turn grows with it (`car_turn_per_km`, up to
    /// `car_turn_max`). Only ever more than the model's own price, so the
    /// hierarchy bounds still bound it.
    pub fn for_drive_leg(&self, straight_m: f64) -> Metric<'g> {
        let mut leg = self.clone();
        let per_km = if self.p.car_turn_per_km.is_finite() {
            self.p.car_turn_per_km.max(0.0)
        } else {
            0.0
        };
        let more = (f64::from(per_km) * straight_m.max(0.0) / 1000.0) as f32;
        let price = self.p.car_turn_extra + more;
        leg.p.car_turn_extra = if self.p.car_turn_max > 0.0 {
            price.min(self.p.car_turn_max.max(self.p.car_turn_extra))
        } else {
            price
        };
        leg.p.car_turn_per_km = 0.0;
        leg.turn_table = None;
        leg.certifying_turn_table = None;
        leg
    }

    /// Exact turn-table CCH for direct queries (`hierarchy::Pool::turn_table_for`).
    pub fn with_turn_table(mut self, table: Option<Arc<crate::hierarchy::TurnTable>>) -> Self {
        if let Some(tt) = table
            && self.nonnegative_turns()
            && !self.sided()
            && !(self.car && (!self.p.car_turn_per_km.is_finite() || self.p.car_turn_per_km > 0.0))
        {
            self.turn_table = Some(tt);
            self.certifying_turn_table = None;
        }
        self
    }

    /// Dominating base turn-table CCH for exact zero-touch optimality
    /// certification (`hierarchy::Pool::certifying_turn_table_for`) when `self`
    /// has no exact turn-table of its own. Ignored unless `cost::exact_dominance`
    /// certifies penalty-only dominance over `base_params`.
    pub fn with_certifying_turn_table(mut self, cert: Option<(Arc<crate::hierarchy::TurnTable>, Params)>) -> Self {
        if self.turn_table.is_none()
            && let Some((table, base_params)) = cert
            && super::exact_dominance(&base_params, &self.p).is_some()
        {
            let base = Metric::lazy(self.g, base_params);
            self.certifying_turn_table = Some(Arc::new(CertifyingTurnTable { table, base }));
        }
        self
    }

    #[inline]
    pub(crate) fn overlay_penalty(&self, edge: u32) -> f32 {
        self.overlay.as_ref().map_or(0.0, |o| o.penalty(edge))
    }

    #[inline]
    pub(super) fn is_alleycat_view(&self) -> bool {
        self.alleycat_view
    }

    /// Splits a bike/walk junction turn cost (`Metric::turn`) into exact
    /// `(turn_angle_cost, crossing_cost)` seconds such that their sum equals `turn()`.
    pub(super) fn explain_turn_split(&self, de_in: u32, de_out: u32) -> (f64, f64) {
        if self.car {
            let total = self.car_turn(de_in, de_out);
            let phys = self.car_turn_seconds(de_in, de_out);
            if total.is_finite() && phys.is_finite() {
                return (f64::from((total - phys).max(0.0)), 0.0);
            }
            return (0.0, 0.0);
        }
        let total = self.turn(de_in, de_out);
        if !total.is_finite() || total == 0.0 {
            return (0.0, 0.0);
        }
        let t = &self.p;
        if de_out == de_in ^ 1 {
            return (f64::from(total), 0.0);
        }
        if !t.turns {
            return (0.0, 0.0);
        }
        if !t.alleycat && self.g.same_street_context(de_in, de_out) {
            return (0.0, f64::from(total));
        }
        let v = self.g.head(de_in);
        if self.walk_crossing(v, de_in, de_out) > 0.0 {
            return (0.0, f64::from(total));
        }
        let delta = angle_delta(self.g.bearing_in(de_in), self.g.bearing_out(de_out));
        let a = delta.abs();
        let angle_cost = if a >= 30.0 {
            let mut c = if delta > 0.0 { t.right } else { t.left };
            if a >= 120.0 {
                c += t.sharp_extra;
            }
            f64::from(c)
        } else {
            0.0
        };
        let crossing_cost = f64::from(total) - angle_cost;
        (angle_cost, crossing_cost)
    }

    /// Whether this metric carries an overlay (avoid areas, penalties).
    #[inline]
    pub fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    /// Whether a physical stretch is hard-excluded by this metric's overlay.
    #[inline]
    pub fn is_blocked(&self, edge: u32) -> bool {
        self.overlay.as_deref().is_some_and(|o| o.is_blocked(edge))
    }

    /// The hierarchy's estimate for this model (`hierarchy::Pool::potential_for`):
    /// its potential, divisor and weight a metre. Long legs are searched exactly.
    /// None, a divisor under 1 or not finite, a weight a metre below nothing, or
    /// a model the potential can't bound (`bounded_by_potential`), leaves the
    /// model as it was.
    pub fn with_potential(mut self, potential: Option<crate::hierarchy::Estimate>) -> Self {
        if let Some(e) = potential
            && e.divide.is_finite()
            && e.divide >= 1.0
            && e.per_m.is_finite()
            && e.per_m >= 0.0
            && e.blend.as_ref().is_none_or(|b| b.1.is_finite() && b.1 > 0.0 && b.1 < 1.0)
            && self.bounded_by_potential()
        {
            self.potential = Some(e);
            self.secondary_potential = None;
        }
        self
    }

    /// Optional second certified hierarchy lower bound for `max(b1, b2)`
    /// guidance on loose custom profiles (`hierarchy::Pool::potentials_among`).
    /// Ignored unless a non-blended primary potential is already attached and
    /// the secondary bound is valid and non-blended.
    pub fn with_secondary_potential(mut self, secondary: Option<crate::hierarchy::Estimate>) -> Self {
        if let Some(e) = secondary
            && self.potential.as_ref().is_some_and(|p| p.blend.is_none())
            && e.blend.is_none()
            && e.divide.is_finite()
            && e.divide >= 1.0
            && e.per_m.is_finite()
            && e.per_m >= 0.0
            && self.bounded_by_potential()
        {
            self.secondary_potential = Some(e);
        }
        self
    }

    /// Attach a primary and optional secondary certified hierarchy estimate
    /// (`hierarchy::Pool::potentials_for` / `potentials_among`).
    pub fn with_potentials(self, pair: Option<(crate::hierarchy::Estimate, Option<crate::hierarchy::Estimate>)>) -> Self {
        match pair {
            Some((primary, secondary)) => self.with_potential(Some(primary)).with_secondary_potential(secondary),
            None => self,
        }
    }

    /// Attach a symmetric physical-distance CCH sidecar (`SWDIST01`, `<hier>.dist`)
    /// when its scope strictly admits this metric and turn/side relaxation holds.
    /// A `rider`-scoped distance hierarchy is never attached to a car metric.
    pub fn with_dist_potential(mut self, dist: Option<Arc<crate::hierarchy::distance::DistancePotentials>>) -> Self {
        if let Some(d) = dist
            && d.admits_metric(&self)
            && self.nonnegative_turns()
            && (!self.sided() || self.p.absent_side_factor >= 1.0)
        {
            self.dist_potential = Some(d);
        }
        self
    }

    /// Whether a potential worked out with turns left out (or their least
    /// folded in) can bound this model: no turn or crossing price below
    /// zero, and on a sided walk no side cheaper than its street.
    pub fn bounded_by_potential(&self) -> bool {
        self.nonnegative_turns() && (!self.sided() || self.p.absent_side_factor >= 1.0)
    }

    /// Every weight worked out once and kept.
    pub fn cached(g: &'g Graph, p: Params) -> Metric<'g> {
        let mut m = Metric::lazy(g, p);
        let w: Vec<f32> = (0..g.n_edges() as u32 * 2).into_par_iter().map(|de| m.compute(de).0).collect();
        // Every positive-length stretch counts, including short connectors:
        // skipping a cheap one can make A* stop before the cheapest route.
        let bound = (0..g.n_edges() * 2)
            .into_par_iter()
            .filter_map(|de| {
                let len = g.edge_len(de >> 1);
                (len > 0.0 && w[de].is_finite()).then(|| w[de] / len)
            })
            .reduce(|| f32::INFINITY, f32::min);
        // Empty, inaccessible or zero-length graphs keep the model's finite
        // bound, rather than putting infinities and NaNs in the search heap.
        if bound.is_finite() {
            m.min_per_m = bound;
        }
        m.cache = Some(w.into());
        // A view that opens private streets needs their least weight a metre
        // too: the least of every way a view can price a stretch in an area.
        if !m.car {
            let rows = if m.p.foot { g.foot_ends } else { g.bike_ends };
            if !rows.is_empty() {
                m.opened_min_per_m = rows
                    .par_iter()
                    .filter(|r| g.edge_len(r[0] as usize) > 0.0)
                    .flat_map_iter(|r| [r[0] * 2, r[0] * 2 + 1])
                    .map(|de| {
                        let (way, len) = g.edge_way_len((de >> 1) as usize);
                        let own = g.way_hot(way);
                        m.view_variants(de)
                            .into_iter()
                            .map(|wi| m.compute_on(de, way, len, &own, &wi, true).0)
                            .filter(|w| w.is_finite())
                            .fold(f32::INFINITY, |least, w| least.min(w / len))
                    })
                    .reduce(|| f32::INFINITY, f32::min);
            }
        }
        m
    }

    /// Every way a view may see a direction of a stretch in an area: an
    /// ends-only street opened, in its leg's own area and in another's
    /// (scofflaw's `Private` liberty); for scofflaw, a public street behind
    /// private gates in another's. Only for the cached bound.
    fn view_variants(&self, de: u32) -> Vec<graph::HotWay> {
        let (g, foot) = (self.g, self.p.foot);
        match crate::rider_ends::opened_hot(g, de, foot) {
            Some(wi) => {
                let mut home = wi;
                home.flags3 &= !graph::W3_PRIVATE;
                vec![wi, home]
            }
            None if self.p.alleycat && !crate::rider_ends::ends_only(g, de >> 1, foot) => {
                let mut wi = g.way_hot_of(de);
                wi.flags3 |= graph::W3_PRIVATE;
                vec![wi]
            }
            None => Vec::new(),
        }
    }

    /// This model with private streets open as `view` says: a cheap
    /// request view, as `with_overlay`'s. Never for the car, whose
    /// ends-only rule is its own (`car::Ends`).
    pub fn with_rider_view(&self, view: crate::rider_ends::View) -> Self {
        if self.car {
            return self.clone();
        }
        Self {
            ends: Some(Arc::new(view)),
            alleycat_view: self.p.alleycat,
            min_per_m: self.min_per_m.min(self.opened_min_per_m),
            ..self.clone()
        }
    }

    /// This view's private streets, if it opens any.
    pub fn rider_view(&self) -> Option<&crate::rider_ends::View> {
        self.ends.as_deref()
    }

    /// Whether this view may use an ends-only area: scofflaw anywhere.
    #[inline]
    fn admits(&self, area: u32) -> bool {
        self.ends.as_ref().is_some_and(|v| self.p.alleycat || v.admits(area))
    }

    /// (weight, seconds) of an ends-only direction this view admits, with
    /// its private access lifted; INF otherwise.
    #[cold]
    fn opened(&self, de: u32) -> (f32, f32) {
        match self.opened_way(de) {
            // Scofflaw rides an opened street, at its own speed: in its own
            // areas without the liberty's price, in another's with it.
            Some(wi) => {
                let (way, len) = self.g.edge_way_len((de >> 1) as usize);
                let own = self.g.way_hot(way);
                self.compute_on(de, way, len, &own, &wi, true)
            }
            None => (INF, INF),
        }
    }

    /// Scofflaw on a public stretch behind private gates, in an area its
    /// leg doesn't start or end in: priced as the liberty it lists, as a
    /// private street there is. None anywhere else.
    #[cold]
    fn behind_gates(&self, de: u32) -> Option<(f32, f32)> {
        let (g, view) = (self.g, self.ends.as_ref()?);
        let e = de >> 1;
        if !crate::rider_ends::in_bike_area(g, e) || crate::rider_ends::area_of(g, e, false).is_none_or(|a| view.admits(a)) {
            return None;
        }
        let (way, len) = g.edge_way_len((de >> 1) as usize);
        let own = g.way_hot(way);
        let mut wi = own;
        wi.flags3 |= graph::W3_PRIVATE;
        Some(self.compute_on(de, way, len, &own, &wi, true))
    }

    /// An ends-only direction's way as this view opens it, if it does. In
    /// its leg's own areas scofflaw rides it as any route there may, without
    /// the `Private` liberty; elsewhere it takes that liberty.
    pub(super) fn opened_way(&self, de: u32) -> Option<graph::HotWay> {
        let (g, foot) = (self.g, self.p.foot);
        let e = de >> 1;
        let view = self.ends.as_ref()?;
        if self.car || !crate::rider_ends::ends_only(g, e, foot) {
            return None;
        }
        let area = crate::rider_ends::area_of(g, e, foot).filter(|&a| self.admits(a))?;
        let mut wi = crate::rider_ends::opened_hot(g, de, foot)?;
        if self.p.alleycat && view.admits(area) {
            wi.flags3 &= !graph::W3_PRIVATE;
        }
        Some(wi)
    }

    /// The liberties a direction uses under this view. Scofflaw uses
    /// `Private` on any stretch in an area its leg doesn't start or end in,
    /// a private street or a public piece behind private gates alike: no
    /// other route may go there. Its leg's own areas are any route's.
    pub fn liberties(&self, de: u32) -> Vec<Liberty> {
        let mut out: Vec<Liberty> = match self
            .ends
            .as_ref()
            .and_then(|_| (self.compute(de).0 == INF).then(|| self.opened_way(de)).flatten())
        {
            Some(wi) => liberties_of_view(&wi, de).collect(),
            None => liberties(self.g, de).collect(),
        };
        if self.p.alleycat
            && let Some(view) = &self.ends
            && crate::rider_ends::area_of(self.g, de >> 1, false).is_some_and(|a| !view.admits(a))
            && !out.contains(&Liberty::Private)
        {
            let at = out.iter().position(|l| matches!(l, Liberty::Pedestrian | Liberty::Stairs)).unwrap_or(out.len());
            out.insert(at, Liberty::Private);
        }
        out
    }

    /// Whether a barrier closed to this traveller lets this movement through:
    /// a gate that's only private, into or out of an ends-only area this
    /// view admits. Never on a graph without the facts, or without a view.
    #[inline]
    pub(crate) fn gate_opens(&self, v: u32, de_in: u32, de_out: u32) -> bool {
        if self.ends.is_none() || self.car {
            return false;
        }
        let (g, foot) = (self.g, self.p.foot);
        let private = u32::from(if foot { kinds::N_PRIVATE_FOOT } else { kinds::N_PRIVATE_BIKE });
        g.node_flags[v as usize] & private != 0
            && [de_in >> 1, de_out >> 1]
                .iter()
                .any(|&e| crate::rider_ends::area_of(g, e, foot).is_some_and(|a| self.admits(a)))
    }

    /// Whether a junction lets this traveller through for some movement:
    /// it has no barrier closed to them, or a private gate this view opens.
    pub fn passable(&self, v: u32) -> bool {
        let g = self.g;
        if g.node_flags[v as usize] & self.blocks() == 0 {
            return true;
        }
        g.out_arcs(v).iter().any(|&a| self.gate_opens(v, a, a))
    }

    /// Whether every weight was worked out at once and kept (`cached`);
    /// not for weights kept in a pool as they're worked out.
    pub fn is_cached(&self) -> bool {
        self.cache.is_some()
    }

    /// Keep this lazy metric's weights in `pool` as they're worked out,
    /// for it and every view made from it. A cached metric keeps its own.
    pub fn with_weight_pool(mut self, pool: &Arc<crate::weight_cache::WeightPool>) -> Self {
        if self.cache.is_none() {
            self.paged = Some(crate::weight_cache::PagedWeights::new(pool));
        }
        self
    }

    /// Whether this metric keeps its weights in a pool.
    pub fn is_paged(&self) -> bool {
        self.paged.is_some()
    }

    /// `compute`, from the pool where this metric keeps its weights there.
    #[inline]
    fn base(&self, de: u32) -> (f32, f32) {
        match &self.paged {
            Some(paged) => paged.get_or(de, || self.compute(de)),
            None => self.compute(de),
        }
    }

    /// A cheap view of this metric without any request overlay (for checking
    /// base graph connectivity, islands, and car public-road reachability).
    pub fn without_overlay(&self) -> Self {
        Self { overlay: None, ..self.clone() }
    }

    /// Clean public-network, uncached base view of `self` evaluated at
    /// `distance_influence`, reusing precomputed signal/stop bitsets and
    /// `Decided` tables (which do not depend on `distance_influence`).
    pub(crate) fn base_at_distance_influence(&self, distance_influence: f32) -> Self {
        let mut p = self.p.clone();
        p.distance_influence = distance_influence;
        let min_per_m = min_weight_per_m(&p);
        Metric {
            g: self.g,
            p,
            cache: None,
            paged: None,
            side_source: None,
            overlay: None,
            bike_signals: Arc::clone(&self.bike_signals),
            bike_stops: Arc::clone(&self.bike_stops),
            min_per_m,
            potential: None,
            secondary_potential: None,
            turn_table: None,
            certifying_turn_table: None,
            dist_potential: None,
            car: self.car,
            ends: None,
            opened_min_per_m: f32::INFINITY,
            alleycat_view: false,
            decided: self.decided.clone(),
            busy_turns: self.busy_turns,
        }
    }

    /// A cheap request view: cached weights, indexes and bounds stay shared.
    pub fn with_overlay(&self, overlay: Arc<Overlay>) -> Self {
        Self {
            overlay: Some(overlay),
            ..self.clone()
        }
    }

    /// A request view that merges `extra` onto any existing overlay, preserving
    /// hard `INF` exclusions and summing finite penalties.
    pub fn with_merged_overlay(&self, extra: &Overlay) -> Self {
        let merged = match &self.overlay {
            Some(existing) => existing.merged_overlay(extra),
            None => extra.clone(),
        };
        Self {
            overlay: Some(Arc::new(merged)),
            ..self.clone()
        }
    }

    /// Returns a view with additional finite nonnegative per-edge penalties
    /// composed on top of any existing request overlay (preserving all soft
    /// avoid penalties and hard `INF` exclusions).
    pub fn with_extra_overlay(&self, extra_penalties: impl IntoIterator<Item = (u32, f32)>) -> Self {
        let overlay = match &self.overlay {
            Some(existing) => existing.merged_with(extra_penalties),
            None => Overlay::with_blocked(Vec::new(), Vec::new()).merged_with(extra_penalties),
        };
        self.with_overlay(Arc::new(overlay))
    }

    /// A different base model used by the same request (Calm's cap retries).
    /// It keeps the request's private streets too.
    pub fn with_overlay_from(mut self, base: &Metric) -> Self {
        self.overlay = base.overlay.clone();
        self.side_source = base.side_source.clone();
        if let Some(view) = &base.ends
            && !self.car
        {
            self.ends = Some(view.clone());
            self.alleycat_view = self.p.alleycat;
            self.min_per_m = self.min_per_m.min(self.opened_min_per_m);
        }
        self
    }

    /// The weight of travelling a direction; INF where it can't be used.
    #[inline]
    pub fn weight(&self, de: u32) -> f32 {
        let base = match &self.cache {
            Some(c) => c[de as usize],
            None => {
                #[cfg(feature = "lazy-profile")]
                crate::search::lazy_profile::compute(de, false);
                self.base(de).0
            }
        };
        // A private street this request's view opens; for scofflaw's
        // views, a public one behind private gates priced as its liberty.
        let base = if base == INF {
            if self.ends.is_some() { self.opened(de).0 } else { base }
        } else if self.alleycat_view {
            self.behind_gates(de).map_or(base, |c| c.0)
        } else {
            base
        };
        match &self.overlay {
            Some(o) => base + o.penalty(de >> 1),
            None => base,
        }
    }

    /// Riding time for a direction, seconds.
    pub fn seconds(&self, de: u32) -> f32 {
        #[cfg(feature = "lazy-profile")]
        crate::search::lazy_profile::compute(de, true);
        let secs = self.base(de).1;
        if secs == INF {
            if self.ends.is_some() { self.opened(de).1 } else { secs }
        } else if self.alleycat_view {
            self.behind_gates(de).map_or(secs, |c| c.1)
        } else {
            secs
        }
    }

    /// `weight` and `seconds` together, each to the bit, from one working
    /// out of the direction: what a tree asks of every street it reaches.
    pub fn weight_and_seconds(&self, de: u32) -> (f32, f32) {
        let (computed, secs) = self.base(de);
        let base = match &self.cache {
            Some(c) => c[de as usize],
            None => computed,
        };
        let opened = if (base == INF || secs == INF) && self.ends.is_some() {
            Some(self.opened(de))
        } else {
            None
        };
        let gated = if self.alleycat_view && (base != INF || secs != INF) {
            self.behind_gates(de)
        } else {
            None
        };
        let base = if base == INF {
            opened.map_or(base, |c| c.0)
        } else {
            gated.map_or(base, |c| c.0)
        };
        let secs = if secs == INF {
            opened.map_or(secs, |c| c.1)
        } else {
            gated.map_or(secs, |c| c.1)
        };
        match &self.overlay {
            Some(o) => (base + o.penalty(de >> 1), secs),
            None => (base, secs),
        }
    }

    #[inline]
    pub fn usable(&self, de: u32) -> bool {
        self.weight(de).is_finite()
    }

    /// Make every stretch `keep` says no to unusable (for laying another
    /// engine's line onto the graph). Caches the metric if it wasn't.
    pub fn restrict(&mut self, keep: impl Fn(usize) -> bool + Sync) {
        if self.cache.is_none() {
            let w: Vec<f32> = (0..self.g.n_edges() as u32 * 2).into_par_iter().map(|de| self.compute(de).0).collect();
            self.cache = Some(w.into());
            self.paged = None;
        }
        let c = Arc::make_mut(self.cache.as_mut().unwrap());
        self.turn_table = None;
        self.certifying_turn_table = None;
        for e in 0..self.g.n_edges() {
            if !keep(e) {
                c[e * 2] = INF;
                c[e * 2 + 1] = INF;
            }
        }
    }

    /// Whether this metric is the car model's.
    #[inline]
    pub fn is_car(&self) -> bool {
        self.car
    }

    /// Whether any busy or crossing turn price is active on this metric.
    #[inline]
    pub(crate) fn has_busy_turns(&self) -> bool {
        self.busy_turns
    }

    /// Whether a search under this model reads via-way bans: the car's own,
    /// or the bike's (walkers ignore bans).
    pub fn has_via_bans(&self) -> bool {
        if self.car {
            !self.g.car_via_turns.is_empty()
        } else {
            !self.p.foot && self.g.has_via_bans()
        }
    }

    /// (weight, seconds) for a direction under this model.
    pub(super) fn compute(&self, de: u32) -> (f32, f32) {
        if self.car {
            return self.compute_car(de);
        }
        let e = (de >> 1) as usize;
        if self.p.foot {
            match self.g.layout {
                graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                    let he = edges_hot[e];
                    let own = &ways_hot[he.way as usize];
                    self.compute_foot(de, he.way, he.len, own, own)
                }
                graph::GraphLayout::V4 { edge_way, edge_len, ways, .. } => {
                    let way = edge_way[e];
                    let own = &ways[way as usize];
                    let dir = if de & 1 == 1 { graph::FOOT_BWD } else { graph::FOOT_FWD };
                    if own.foot & dir == 0 {
                        return (INF, INF);
                    }
                    self.compute_foot(de, way, edge_len[e], own, own)
                }
            }
        } else {
            match self.g.layout {
                graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                    let he = edges_hot[e];
                    let own = &ways_hot[he.way as usize];
                    self.compute_bike(de, he.way, he.len, own, own, false)
                }
                graph::GraphLayout::V4 { edge_way, edge_len, ways, .. } => {
                    let way = edge_way[e];
                    let own = &ways[way as usize];
                    if !self.p.alleycat && !own.has(graph::W_BIKE) {
                        return (INF, INF);
                    }
                    self.compute_bike(de, way, edge_len[e], own, own, false)
                }
            }
        }
    }

    /// (weight, seconds) for a rider's direction with the way's access facts
    /// taken from `wi`: the stretch's own, or a private street's opened
    /// facts (`rider_ends::opened_hot`), which differ from them in access alone.
    /// `opened`: an opened private street, or a street behind private gates,
    /// which scofflaw rides at its riding speed whether or not it lists it.
    fn compute_on<W: WayView>(&self, de: u32, way: u32, len: f32, own: W, wi: W, opened: bool) -> (f32, f32) {
        if self.p.foot {
            self.compute_foot(de, way, len, own, wi)
        } else {
            self.compute_bike(de, way, len, own, wi, opened)
        }
    }

    /// Capped/convex street-character priority multiplier for stretch `e`.
    ///
    /// Fast path: exits immediately with `1.0` when `!decided.character` (zero
    /// `.char` memory access for non-character profiles), and exits in 1 occupancy
    /// bit load when `e` has no active character score. Falls back to
    /// `AREA_VIBRANT*` when the graph has no `.char` sidecar without double-counting.
    #[inline]
    pub(super) fn char_priority(&self, e: usize) -> f32 {
        let d = &self.decided;
        if !d.character {
            return 1.0;
        }
        let g = self.g;
        if g.has_character() {
            if d.char_pos.is_empty() && d.char_neg.is_empty() {
                return 1.0;
            }
            let Some(idx) = g.char_active_index(e) else {
                return 1.0;
            };
            let Some(packed) = g.char_scores_packed_at(idx) else {
                return 1.0;
            };
            let urban_mod = match d.char_tod_weights {
                Some(tw) => 0.35 + 0.65 * f64::from(g.char_tod_activity_at(idx, tw)),
                None => 1.0,
            };
            let nib = |slot: u8| -> u8 {
                let s = usize::from(slot);
                let b = packed[s >> 1];
                if s & 1 == 0 { b & 0x0f } else { b >> 4 }
            };
            let boost = if d.char_pos.is_empty() {
                1.0f64
            } else {
                let mut max_b = 0.0f64;
                let mut sum_b = 0.0f64;
                for &(slot, ln_f) in &d.char_pos {
                    let n = nib(slot);
                    if n != 0 {
                        let mut s = f64::from(n) / 15.0;
                        if d.waterfront_slot != Some(slot) {
                            s *= urban_mod;
                        }
                        let b = s * ln_f;
                        if b > max_b {
                            max_b = b;
                        }
                        sum_b += b;
                    }
                }
                if sum_b > 0.0 {
                    (max_b + 0.35 * (sum_b - max_b)).exp().min(d.char_cap)
                } else {
                    1.0
                }
            };
            let mut avoid = 1.0f64;
            for &(slot, f) in &d.char_neg {
                let n = nib(slot);
                if n != 0 {
                    let mut s = f64::from(n) / 15.0;
                    if d.waterfront_slot != Some(slot) {
                        s *= urban_mod;
                    }
                    avoid *= f.powf(s);
                }
            }
            (boost * avoid) as f32
        } else if d.vibrant_fallback != 1.0 && g.area(e) & vibrant_flag(g, &self.p) != 0 {
            d.vibrant_fallback
        } else {
            1.0
        }
    }

    #[inline(never)]
    fn compute_bike<W: WayView>(&self, de: u32, way: u32, len: f32, own: W, wi: W, opened: bool) -> (f32, f32) {
        let (g, p, d) = (self.g, &self.p, &self.decided);
        let way_flags = g.way_flag_bits(way);
        let car_free = way_flags & graph::WF_CAR_FREE != 0;
        let protected = self.protected_on(own, de);
        let (gp, pushing) = if p.alleycat {
            courier_priority_of(wi, de, p)
        } else {
            bike_priority_of(wi, de, if protected { kinds::TRACK_PRIORITY } else { 0.0 })
        };
        if gp <= 0.0 {
            return (INF, INF);
        }
        let mut pr = gp
            * match d.rules {
                Rules::ReferenceCalm => reference_calm_streets(own, de),
                Rules::Safer => calm_streets(de, own, protected, way_flags),
                Rules::Direct => direct_streets(own, de),
                Rules::Explore => explore_streets(own, way_flags),
                _ => 1.0,
            };
        // A custom profile's road types and fast roads (all 1 in a built-in:
        // multiplying by 1 changes no weight).
        if d.class_dials {
            pr *= p.class_dials[class_dial_index_view(wi, protected)];
        }
        if p.fast_road_factor != 1.0 && !protected && !car_free && wi.rc() != RoadClass::Cycleway && fast_road(wi, de) {
            pr *= p.fast_road_factor;
        }
        if p.wide_tertiary_factor != 1.0 && !protected && !car_free && own.rc() == RoadClass::Tertiary && own.lanes() >= 4 {
            pr *= p.wide_tertiary_factor;
        }
        let facility = if pushing { None } else { g.facility_of(way, own.infra(), de) };
        let (setting, speed_factor) = self.modifier_factors(de, way, own, protected, car_free, facility);
        pr *= setting;
        // `riding_level`.
        match if protected { kinds::QUIET } else { own.level() } {
            kinds::BUSY => {
                pr *= p.busy_factor;
                if p.busy_grade != 1.0 {
                    let speed = if de & 1 == 0 { wi.maxspeed_fwd() } else { wi.maxspeed_bwd() };
                    let severity = (kinds::traffic_points(wi.rc(), Some(speed), Some(wi.lanes())) - 2.0).max(0.0);
                    // Clamp here too: Params can be constructed without builtin's
                    // validation. Grading must never make a stretch cheaper.
                    pr *= d.busy_grade(p, severity);
                }
            }
            kinds::MODERATE => pr *= p.moderate_factor,
            _ => {}
        }
        if matches!(
            wi.rc(),
            RoadClass::Footway | RoadClass::Pedestrian | RoadClass::Path | RoadClass::Steps | RoadClass::Platform
        ) && wi.infra_best() != kinds::INFRA_PATH
        {
            pr *= p.footway_factor;
        }
        // Each factor of 1 changes nothing.
        if d.areas {
            let area = g.area((de >> 1) as usize);
            if area & graph::AREA_PARK != 0 {
                pr *= p.park_factor;
            }
            pr *= sight_priority(area, p.sight_factor);
        }
        if d.character {
            pr *= self.char_priority((de >> 1) as usize);
        }
        if pr <= 0.0 {
            return (INF, INF);
        }
        let riding = p.alleycat && wi.rc() != RoadClass::Steps && (opened || liberties_of_view(wi, de).next().is_some());
        let v = bike_speed(
            g,
            BikeSpeedArgs {
                de,
                way,
                len,
                wi: own,
                pushing_against_oneway: pushing,
                riding,
                facility,
            },
        ) * speed_factor;
        let secs = len / (v / 3.6);
        let w = secs / pr + len * p.distance_influence / 1000.0;
        if w.is_finite() && w >= 0.0 && secs.is_finite() && secs >= 0.0 {
            (w, secs)
        } else {
            (INF, INF)
        }
    }

    /// (weight, seconds) for a direction by car: its length at the way's
    /// stored speed (a ferry's comes from its duration), scaled by road extras,
    /// road-class dials, and toll/ferry priorities. Ends-only directions keep
    /// their weight: the search admits them only in a drive's own areas
    /// (`car::Ends`), never in the shared weights.
    fn compute_car(&self, de: u32) -> (f32, f32) {
        let e = (de >> 1) as usize;
        let has_extra = self.p.car_motorway_extra != 0.0 || self.p.car_trunk_extra != 0.0;
        let has_priority = self.decided.class_dials || self.p.car_toll_priority != 1.0 || self.p.car_ferry_priority != 1.0;
        let need_rc = has_extra || self.decided.class_dials;
        let (v, flags, len, rc) = match self.g.layout {
            graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                let he = edges_hot[e];
                let Some(c) = self.g.car_ways.get(he.way as usize) else {
                    return (INF, INF);
                };
                let v = if de & 1 == 0 { c.fwd } else { c.bwd };
                if v == 0 {
                    return (INF, INF);
                }
                let rc = if need_rc { ways_hot[he.way as usize].rc() } else { RoadClass::Other };
                (v, c.flags, he.len, rc)
            }
            graph::GraphLayout::V4 { edge_way, edge_len, ways, .. } => {
                let way = edge_way[e];
                let Some(c) = self.g.car_ways.get(way as usize) else {
                    return (INF, INF);
                };
                let v = if de & 1 == 0 { c.fwd } else { c.bwd };
                if v == 0 {
                    return (INF, INF);
                }
                let rc = if need_rc { ways[way as usize].rc() } else { RoadClass::Other };
                (v, c.flags, edge_len[e], rc)
            }
        };
        let secs = len / (f32::from(v) / 3.6);
        let climb = if self.decided.hills == Hills::Avoid && self.p.hills_strength > 0.0 {
            self.g.climb(de).0.max(0.0) * self.p.hills_strength
        } else {
            0.0
        };
        let extra = if has_extra {
            match rc {
                RoadClass::Motorway => self.p.car_motorway_extra,
                RoadClass::Trunk => self.p.car_trunk_extra,
                _ => 0.0,
            }
        } else {
            0.0
        };
        if !has_priority {
            return (secs + secs * extra + climb + len * self.p.distance_influence / 1000.0, secs);
        }
        let mut pr = if self.decided.class_dials { self.p.class_dials[rc as usize] } else { 1.0 };
        if flags & crate::car::CAR_TOLL != 0 {
            pr *= self.p.car_toll_priority;
        }
        if flags & crate::car::CAR_FERRY != 0 {
            pr *= self.p.car_ferry_priority;
        }
        if pr <= 0.0 {
            return (INF, INF);
        }
        let base = if extra != 0.0 { secs + secs * extra } else { secs };
        let w = base / pr + climb + len * self.p.distance_influence / 1000.0;
        if w.is_finite() && w >= 0.0 && secs.is_finite() && secs >= 0.0 {
            (w, secs)
        } else {
            (INF, INF)
        }
    }

    /// A turn by car, seconds. Closed at a car barrier except for turning back
    /// there (as car islands are built), and at a car ban. Otherwise a wait at
    /// a light, once per junction (a light at the start of the stretch just
    /// driven, under 40 m back, was this one's: divided roads map one on each
    /// carriageway), a stop sign or a give way; then a U-turn's price, or
    /// OSRM's turn delay where three or more car roads meet, plus the style's
    /// preference costs.
    pub(crate) fn car_turn(&self, de_in: u32, de_out: u32) -> f32 {
        let j = self.car_junction(de_in);
        if self.prefers_turns() {
            j.turn::<true>(self, de_in, de_out)
        } else {
            j.turn::<false>(self, de_in, de_out)
        }
    }

    /// fewer-turns prices turns.
    #[inline]
    fn prefers_turns(&self) -> bool {
        self.p.car_turn_extra != 0.0 || self.p.car_bend_extra != 0.0
    }

    /// Physical turn and junction delay, excluding style preferences.
    pub(crate) fn car_turn_seconds(&self, de_in: u32, de_out: u32) -> f32 {
        self.car_junction(de_in).turn::<false>(self, de_in, de_out)
    }

    /// What a drive arriving by `de_in` meets at its junction, read once
    /// for all the turns out of it.
    fn car_junction(&self, de_in: u32) -> CarJunction {
        let g = self.g;
        let v = g.head(de_in);
        let flags = g.node_flags[v as usize];
        let k = crate::car::knobs();
        let wait = if flags & u32::from(kinds::N_SIGNALS) != 0 {
            let short = g.edge_len((de_in >> 1) as usize) < k.signal_cluster_m;
            if short && g.node_flags[g.tail(de_in) as usize] & u32::from(kinds::N_SIGNALS) != 0 {
                0.0
            } else {
                k.signal
            }
        } else if flags & u32::from(kinds::N_STOP | kinds::N_STOP_ALL) != 0 {
            k.stop
        } else if flags & u32::from(kinds::N_GIVE_WAY) != 0 {
            k.give_way
        } else {
            0.0
        };
        let arcs = g.out_arcs(v);
        // Three or more car roads, either way along them (a stretch's two directions share one way).
        let junction = arcs.len() > 2
            && arcs
                .iter()
                .filter(|&&a| crate::car::way(g, a).is_some_and(|c| c.fwd > 0 || c.bwd > 0))
                .take(3)
                .count()
                > 2;
        let (ring_in, left_hand) = if junction {
            let (wf, wf3) = g.way_car_turn_in_of(de_in);
            (wf & graph::W_ROUNDABOUT != 0, wf3 & graph::W3_LEFT_HAND != 0)
        } else {
            (false, false)
        };
        CarJunction {
            flags,
            wait,
            junction,
            ring_in,
            left_hand,
            bearing_in: if junction { g.bearing_in(de_in) } else { 0.0 },
            turn: k.turn,
            oncoming: k.oncoming,
        }
    }

    /// Rider settings (new rider, cargo bike, hill preference) and preferAlleys:
    /// (priority factor, speed factor). A protected lane (`protected`) counts
    /// as the cycleway it's priced as: a new rider's secondary and a cargo
    /// bike's main road are about riding in their traffic. A car-free street
    /// (`car_free`) similarly avoids traffic-driven secondary/main-road penalties.
    pub(super) fn modifier_factors<W: WayView>(
        &self,
        de: u32,
        way: u32,
        wi: W,
        protected: bool,
        car_free: bool,
        facility: Option<&graph::FacilityFacts>,
    ) -> (f32, f32) {
        let (g, p, d) = (self.g, &self.p, &self.decided);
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
        let (mut pr, mut speed) = (1.0f32, 1.0f32);
        if p.new_rider && !p.alleycat && !car_free && rc == RoadClass::Secondary {
            pr *= p.new_rider_secondary;
        }
        if p.prefer_alleys && !p.alleycat && wi.has3(graph::W3_ALLEY) {
            pr *= p.alley_factor;
        }
        if p.cargo && !p.alleycat {
            if rc == RoadClass::Steps {
                pr *= 0.01;
            }
            if width != graph::NO_WIDTH && width < 20 {
                pr *= 0.1;
            }
            if rc == RoadClass::Cycleway {
                pr *= 2.2;
            }
            if wi.bike_net() != 0 {
                pr *= 1.9;
            }
            if slope > 4.0 {
                pr *= 0.3;
            }
            if slope > 2.0 {
                pr *= 0.6;
            }
            if rc == RoadClass::Residential && ms <= 30.0 {
                pr *= 1.6;
            }
            if !car_free && (rc == RoadClass::Primary || (ms > 50.0 && ms < 150.0)) {
                pr *= 0.2;
            }
            if rough() {
                pr *= 0.3;
            }
            if slope > 3.0 {
                speed *= 0.6;
            }
        }
        // Each factor to the hills' strength (`Decided::hill`).
        let f = &d.hill;
        match d.hills {
            Hills::Avoid => {
                if slope > 6.0 {
                    pr *= f[0];
                }
                if slope > 4.0 {
                    pr *= f[1];
                }
                if slope <= 2.0 {
                    pr *= f[2];
                }
                if matches!(rc, RoadClass::Residential | RoadClass::Cycleway) {
                    pr *= f[3];
                }
            }
            Hills::Seek => {
                if slope > 6.0 {
                    pr *= f[0];
                }
                if slope > 4.0 {
                    pr *= f[1];
                }
                if slope > 2.0 {
                    pr *= f[2];
                }
                if (-1.0..=1.0).contains(&slope) {
                    pr *= f[3];
                }
                if steepest > 10.0 {
                    pr *= f[4];
                }
                if rc == RoadClass::Cycleway || wi.bike_net() != 0 {
                    pr *= f[5];
                }
                if rough() {
                    pr *= f[6];
                }
                if rc == RoadClass::Residential {
                    pr *= f[7];
                }
            }
            Hills::Any | Hills::Other => {}
        }
        (pr, speed)
    }

    /// (weight, seconds) for a direction on foot, its access from `wi`.
    #[inline(never)]
    fn compute_foot<W: WayView>(&self, de: u32, way: u32, len: f32, own: W, wi: W) -> (f32, f32) {
        let (g, p, d) = (self.g, &self.p, &self.decided);
        let mut pr = foot_priority_of(wi, de);
        if pr <= 0.0 {
            return (INF, INF);
        }
        pr *= match d.rules {
            Rules::DirectWalk => walk_direct_streets(own),
            Rules::LocalWalk => walk_calm_streets(g, de, own, p.quiet_unmarked_crossings),
            Rules::ExploreWalk => walk_explore_streets(g, de, own, p.quiet_unmarked_crossings),
            _ => 1.0,
        };
        if wi.has2(graph::W2_SIDEWALK) {
            pr *= p.sidewalk_factor;
        }
        // A dial of 1 changes nothing.
        if d.class_dials {
            pr *= p.class_dials[class_dial_index_view(wi, false)];
        }
        pr *= walk_area_priority(g, de, p);
        if d.character {
            pr *= self.char_priority((de >> 1) as usize);
        }
        if p.step_free {
            let rough = g.way_is_rough_baked(way).unwrap_or_else(|| d.rough.get(g, g.way_surface(way)));
            pr *= step_free_priority(g, de, own, rough);
        }
        // The hills setting, as for bikes.
        let (setting, _) = self.modifier_factors(de, way, own, false, false, None);
        pr *= setting;
        if pr <= 0.0 {
            return (INF, INF);
        }
        let secs = len / (foot_speed(g, de, way, len, own, p.walk_slopes) / 3.6);
        let w = secs / pr + len * p.distance_influence / 1000.0;
        if w.is_finite() && w >= 0.0 && secs.is_finite() && secs >= 0.0 {
            (w, secs)
        } else {
            (INF, INF)
        }
    }

    /// Whether this model rides a direction on a protected lane, apart from
    /// the road's traffic (`Params::protected_as_cycleway`).
    #[inline(always)]
    pub(super) fn protected_on<W: WayView>(&self, own: W, de: u32) -> bool {
        self.protected_infra(own.infra(), de)
    }

    /// Like `protected_on`, using a raw `infra` byte without packing `HotWay`.
    #[inline(always)]
    pub(super) fn protected_infra(&self, infra: u8, de: u32) -> bool {
        self.p.protected_as_cycleway && !self.p.foot && {
            let inf = if infra & kinds::INFRA_BY_DIRECTION == 0 {
                infra
            } else if de & 1 == 1 {
                (infra >> 3) & 7
            } else {
                infra & 7
            };
            inf == kinds::INFRA_PROTECTED
        }
    }

    /// How busy the traffic a direction rides in is: its road's, or quiet on
    /// a protected lane the model rides apart from it. A street being
    /// crossed, or turned across, is judged by its road's level.
    #[inline]
    pub(super) fn riding_level(&self, de: u32) -> u8 {
        let (lv, infra, _, _) = self.g.way_turn_arm_of(de);
        if self.protected_infra(infra, de) { kinds::QUIET } else { lv }
    }

    /// The barrier flag that closes a junction to this model's traveller.
    pub(crate) fn blocks(&self) -> u32 {
        u32::from(if self.car {
            kinds::N_BLOCKS_CAR
        } else if self.p.foot {
            kinds::N_BLOCKS_FOOT
        } else {
            kinds::N_BLOCKS_BIKE
        })
    }

    /// Whether dropping a nonnegative turn cost is a valid relaxation.
    /// Experimental CLI parameters may contain negative prices; retain their
    /// existing search behavior instead of applying the dominance shortcut.
    pub(crate) fn nonnegative_turns(&self) -> bool {
        self.p.nonnegative_turns() && (!self.car || crate::car::knobs().nonnegative())
    }

    /// A conservative upper bound on any finite cost `turns_from_allowed` can
    /// produce for this metric, or `INF` when unbounded / cars / negative turns.
    pub(crate) fn max_finite_turn(&self) -> f32 {
        if self.car || !self.nonnegative_turns() {
            return INF;
        }
        let t = &self.p;
        let u = if t.u_turn.is_finite() { t.u_turn } else { 0.0 };
        if !t.turns {
            return u;
        }
        let sf = 1.0f32.max(t.cross_stop_all_factor).max(t.cross_stop_approach_factor);
        let busy = |lit: f32, unlit: f32| lit.max(unlit * sf);
        let non_u = busy(t.cross_busy_light, t.cross_busy)
            + t.cross_moderate
            + t.enter_busy
            + t.right.max(t.left)
            + t.sharp_extra
            + busy(t.left_across_busy_light, t.left_across_busy)
            + busy(t.cross_busy_light, t.cross_busy)
            + busy(t.through_busy_light, t.through_busy);
        let bound = non_u.max(u);
        if bound.is_finite() { bound * (1.0 + 1e-5) } else { INF }
    }

    /// A search-local fast reader for `(weight, seconds)` on this metric.
    /// When the metric uses a `WeightPool`, avoids TLS lookups and RefCell
    /// borrows on every direction; otherwise falls back to the metric directly.
    pub(crate) fn fast_reader(&self) -> MetricReader<'_, 'g> {
        #[cfg(not(feature = "lazy-profile"))]
        if let Some(paged) = &self.paged
            && self.cache.is_none()
            && !self.alleycat_view
        {
            return MetricReader::Paged {
                m: self,
                reader: paged.reader(),
                has_ends: self.ends.is_some(),
                has_overlay: self.overlay.is_some(),
            };
        }
        MetricReader::Direct(self)
    }

    /// The cost of turning from `de_in` onto each direction leaving its end,
    /// in `out_arcs` order: `turn` for all of them, reading each street at
    /// the junction once rather than once per turn.
    pub fn turns_from(&self, de_in: u32, out: &mut Vec<f32>) {
        self.turns_from_allowed(de_in, out, |_, _| true);
    }

    /// Price only departures the caller may relax: `allowed` is asked once
    /// for each, with its place in `out_arcs`. Omitted arms still count as
    /// crossing traffic, and output retains the ordinary adjacency order.
    pub(crate) fn turns_from_allowed(&self, de_in: u32, out: &mut Vec<f32>, mut allowed: impl FnMut(usize, u32) -> bool) {
        let g = self.g;
        let v = g.head(de_in);
        let arcs = g.out_arcs(v);
        out.clear();
        if self.car {
            let j = self.car_junction(de_in);
            if self.prefers_turns() {
                out.extend(
                    arcs.iter()
                        .enumerate()
                        .map(|(i, &a)| if allowed(i, a) { j.turn::<true>(self, de_in, a) } else { INF }),
                );
            } else {
                out.extend(
                    arcs.iter()
                        .enumerate()
                        .map(|(i, &a)| if allowed(i, a) { j.turn::<false>(self, de_in, a) } else { INF }),
                );
            }
            return;
        }
        if g.node_flags[v as usize] & self.blocks() != 0 {
            // A private gate this view may open: price each movement on its own.
            if self.ends.is_some() && g.node_flags[v as usize] & u32::from(kinds::N_PRIVATE_BIKE | kinds::N_PRIVATE_FOOT) != 0 {
                out.extend(arcs.iter().enumerate().map(|(i, &a)| if allowed(i, a) { self.turn(de_in, a) } else { INF }));
            } else {
                out.resize(arcs.len(), INF);
            }
            return;
        }
        let t = &self.p;
        if !t.turns || arcs.len() > 16 {
            let bans = !t.foot && g.node_flags[v as usize] & u32::from(kinds::N_TURN_BAN) != 0;
            out.extend(arcs.iter().enumerate().map(|(i, &a)| {
                if !allowed(i, a) {
                    INF
                } else if !t.turns && !bans && a != de_in ^ 1 {
                    0.0
                } else {
                    self.turn(de_in, a)
                }
            }));
            return;
        }
        // Ask once a departure; with none to price, read nothing more.
        let mut mask = 0u16;
        for (i, &a) in arcs.iter().enumerate() {
            if allowed(i, a) {
                mask |= 1 << i;
            }
        }
        if mask == 0 {
            out.resize(arcs.len(), INF);
            return;
        }
        let allowed = |i: usize| mask & (1 << i) != 0;
        debug_assert_eq!(self.busy_turns, busy_turns(t), "Metric::p changed a price after construction");
        let b_in = g.de_bearing[de_in as usize][1];
        let context_in = if t.alleycat { None } else { g.street_context_id(de_in) };
        if !self.busy_turns {
            // Nothing busy or crossed costs anything: every busy price and
            // crossing below adds +0.0, and the cost they'd add to starts at
            // +0.0, so is never -0.0 and adding +0.0 leaves it as it is.
            // Only the turn's own angle and the street it stays on count.
            for (i, &a) in arcs.iter().enumerate() {
                if !allowed(i) {
                    out.push(INF);
                } else if a == de_in ^ 1 {
                    out.push(t.u_turn);
                } else if context_in.is_some() && g.street_context_id(a) == context_in {
                    out.push(0.0);
                } else {
                    let delta = bearing_delta(b_in, g.de_bearing[a as usize][0]);
                    let mut cost = 0.0;
                    if delta.abs() >= 30.0 {
                        cost += if delta > 0.0 { t.right } else { t.left };
                        if delta.abs() >= 120.0 {
                            cost += t.sharp_extra;
                        }
                    }
                    out.push(cost);
                }
            }
            self.ban_turns(de_in, v, arcs, out);
            return;
        }
        // The traffic we ride in, and the road's own, which a turn across it crosses.
        let (road_in, infra_in, flags_in, flags2_in, flags3_in) = g.way_turn_in_of(de_in);
        let protected_in = self.protected_infra(infra_in, de_in);
        let lv_in = if protected_in { kinds::QUIET } else { road_in };
        let left_hand = flags3_in & graph::W3_LEFT_HAND != 0;
        let in_signals = flags2_in & graph::W2_CROSSING_SIGNALS != 0;
        // Each street's heading off ours, how busy its road is, and its hot flags
        // (read once per arm instead of re-indexing edges/ways below).
        let crossing = arcs.len() > 2;
        let mut info = [(0.0f32, 0u8); 16];
        let mut arm_flags = [[0u8; 4]; 16]; // [infra, flags, flags2, 0]
        let mut any_busy_arm = false;
        match g.layout {
            graph::GraphLayout::V5 { edges_hot, ways_hot, .. } => {
                if crossing {
                    for (i, &a) in arcs.iter().enumerate() {
                        let w = &ways_hot[edges_hot[(a >> 1) as usize].way as usize];
                        let lv = w.level();
                        arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                        if lv == kinds::BUSY {
                            any_busy_arm = true;
                        }
                        info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), lv);
                    }
                } else {
                    for (i, &a) in arcs.iter().enumerate() {
                        if allowed(i) && a != de_in ^ 1 {
                            let w = &ways_hot[edges_hot[(a >> 1) as usize].way as usize];
                            arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                            info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), w.level());
                        }
                    }
                }
            }
            graph::GraphLayout::V4 { edge_way, ways, .. } => {
                if crossing {
                    for (i, &a) in arcs.iter().enumerate() {
                        let w = &ways[edge_way[(a >> 1) as usize] as usize];
                        let lv = w.level;
                        arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                        if lv == kinds::BUSY {
                            any_busy_arm = true;
                        }
                        info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), lv);
                    }
                } else {
                    for (i, &a) in arcs.iter().enumerate() {
                        if allowed(i) && a != de_in ^ 1 {
                            let w = &ways[edge_way[(a >> 1) as usize] as usize];
                            arm_flags[i] = [w.infra, w.flags, w.flags2, 0];
                            info[i] = (bearing_delta(b_in, g.de_bearing[a as usize][0]), w.level);
                        }
                    }
                }
            }
        }
        let info = &info[..arcs.len()];
        let arm_flags = &arm_flags[..arcs.len()];
        // At a node of two streets, no other is crossed or passed: the scans
        // over a junction's other arms below would find none.
        let bike_crossings = crossing && t.bike_crossings && !t.foot && lv_in != kinds::BUSY && any_busy_arm;
        let din = de_in >> 1;
        let at = Arrival {
            de_in,
            v,
            arcs,
            info,
            arm_flags,
            ring_in: flags_in & graph::W_ROUNDABOUT != 0,
            protected_in,
            lv_in,
        };
        for (i, &a) in arcs.iter().enumerate() {
            if !allowed(i) {
                out.push(INF);
                continue;
            }
            if a == de_in ^ 1 {
                out.push(t.u_turn);
                continue;
            }
            let [infra_out, flags_out, flags2_out, _] = arm_flags[i];
            // The movement's lights, read only where a price depends on them,
            // reusing flags2 already loaded for de_in and arm `a`.
            let lit = std::cell::OnceCell::new();
            let signals = || {
                *lit.get_or_init(|| {
                    in_signals
                        || flags2_out & graph::W2_CROSSING_SIGNALS != 0
                        || if t.foot {
                            g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
                        } else {
                            self.crossing_signals(v)
                        }
                })
            };
            let protected_out = self.protected_infra(infra_out, a);
            let ring_out = flags_out & graph::W_ROUNDABOUT != 0;
            let (delta, road_out) = info[i];
            let lv_out = if protected_out { kinds::QUIET } else { road_out };
            let out_arm = OutgoingArm {
                index: i,
                ring: ring_out,
                protected: protected_out,
                lv: lv_out,
            };
            if context_in.is_some() && g.street_context_id(a) == context_in {
                out.push(self.median_crossing_level(de_in, a, lv_out, signals) + self.busy_junction_at(&at, out_arm, signals));
                continue;
            }
            let abs = delta.abs();
            let walked = self.walk_crossing(v, de_in, a);
            if walked > 0.0 {
                out.push(walked);
                continue;
            }
            let crosses = bike_crossings
                && lv_out != kinds::BUSY
                && arcs
                    .iter()
                    .zip(info)
                    .any(|(&b, &(off, lv))| lv == kinds::BUSY && b >> 1 != din && b >> 1 != a >> 1 && crosses_busy_line(off, delta));
            let mut cost = if crosses {
                self.busy_price(v, signals(), t.cross_busy_light, t.cross_busy)
            } else {
                0.0
            };
            if !t.foot && lv_in != kinds::BUSY && lv_out == kinds::BUSY {
                cost += t.enter_busy;
            }
            if abs >= 30.0 {
                cost += if delta > 0.0 { t.right } else { t.left };
                if abs >= 120.0 {
                    cost += t.sharp_extra;
                }
                if across_traffic(delta, left_hand) && (road_in == kinds::BUSY || road_out == kinds::BUSY) {
                    cost += self.busy_price(v, signals(), t.left_across_busy_light, t.left_across_busy);
                }
            } else if crossing {
                let (mut left, mut right) = (kinds::QUIET, kinds::QUIET);
                for (&b, &(off, lv)) in arcs.iter().zip(info) {
                    let e = b >> 1;
                    if e == din || e == a >> 1 {
                        continue;
                    }
                    if (45.0..=135.0).contains(&off) {
                        right = right.max(lv);
                    } else if (-135.0..=-45.0).contains(&off) {
                        left = left.max(lv);
                    }
                }
                let worst = left.min(right);
                if worst == kinds::BUSY && lv_in != kinds::BUSY && lv_out != kinds::BUSY && (!t.bike_crossings || t.foot) {
                    cost += self.busy_price(v, signals(), t.cross_busy_light, t.cross_busy);
                } else if worst == kinds::MODERATE && lv_in == kinds::QUIET && lv_out == kinds::QUIET && cost == 0.0 && !signals() {
                    cost += t.cross_moderate;
                }
            }
            out.push(cost + self.median_crossing_level(de_in, a, lv_out, signals) + self.busy_junction_at(&at, out_arm, signals));
        }
        self.ban_turns(de_in, v, arcs, out);
    }

    /// Close the banned turns out of `de_in` at `v` (bikes only).
    #[inline]
    fn ban_turns(&self, de_in: u32, v: u32, arcs: &[u32], out: &mut [f32]) {
        let g = self.g;
        if !self.p.foot && g.node_flags[v as usize] & u32::from(kinds::N_TURN_BAN) != 0 {
            for (&a, cost) in arcs.iter().zip(out) {
                if g.turn_bans.binary_search(&[de_in, a]).is_ok() {
                    *cost = INF;
                }
            }
        }
    }

    /// On foot, crossing a street at a mapped crossing: from a path to a path
    /// through a crossing node on a moderate or busy street, at whatever
    /// angle (a sidewalk often meets its crosswalk at a right angle). The
    /// cost is a fixed one, so a walk doesn't cross without a light unless
    /// it saves real distance; a crosswalk's own length is too short for a
    /// multiplier on it to matter.
    fn walk_crossing(&self, v: u32, de_in: u32, de_out: u32) -> f32 {
        let (g, t) = (self.g, &self.p);
        if !t.foot {
            return 0.0;
        }
        let flags = g.node_flags[v as usize];
        let is_path = |rc: RoadClass, f2: u8| rc.is_path() || f2 & graph::W2_CROSSING != 0;
        let (rc_in, lv_in, f2_in) = g.way_walk_facts_of(de_in);
        let (rc_out, lv_out, f2_out) = g.way_walk_facts_of(de_out);
        let crossed = if is_path(rc_in, f2_in) && is_path(rc_out, f2_out) {
            if flags & u32::from(kinds::N_CROSSING) == 0 {
                return 0.0;
            }
            g.out_arcs(v)
                .iter()
                .filter_map(|&a| {
                    let (rc, lv, f2) = g.way_walk_facts_of(a);
                    (!is_path(rc, f2)).then_some(lv)
                })
                .max()
                .unwrap_or(kinds::QUIET)
        } else {
            // Stepping off a path or a quieter street onto a busier street's
            // carriageway is crossing it, or walking in its traffic: walks
            // reach across a divided street, or a corner with no crosswalk,
            // this way.
            let before = if is_path(rc_in, f2_in) { kinds::QUIET } else { lv_in };
            if is_path(rc_out, f2_out) || lv_out <= before {
                return 0.0;
            }
            lv_out
        };
        let signals = f2_in & graph::W2_CROSSING_SIGNALS != 0 || f2_out & graph::W2_CROSSING_SIGNALS != 0 || flags & u32::from(kinds::N_SIGNALS) != 0;
        match crossed {
            kinds::BUSY => {
                if signals {
                    t.cross_busy_light
                } else {
                    t.cross_busy
                }
            }
            kinds::MODERATE if !signals => t.cross_moderate,
            _ => 0.0,
        }
    }

    /// Control belongs to this movement: the node or either traversed
    /// crossing way. Bikes also retain their existing nearby-node rule;
    /// way signals never enter that shared radius lookup.
    pub fn turn_signals(&self, v: u32, de_in: u32, de_out: u32) -> bool {
        self.g.way_has2_of(de_in, graph::W2_CROSSING_SIGNALS)
            || self.g.way_has2_of(de_out, graph::W2_CROSSING_SIGNALS)
            || if self.p.foot {
                self.g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
            } else {
                self.crossing_signals(v)
            }
    }

    /// The bike rule uses the same 25 m signal radius as the crossing ruler.
    fn crossing_signals(&self, v: u32) -> bool {
        self.g.node_flags[v as usize] & u32::from(kinds::N_SIGNALS) != 0
            || self.bike_signals.get(v as usize / 32).is_some_and(|bits| bits & (1 << (v % 32)) != 0)
    }

    /// Crossing a divided road through its median link: a busy
    /// crossing's price on entering the link, added after all existing turn
    /// costs. A link ridden on a protected lane is quiet to ride, so the
    /// straight-on rule already prices each carriageway it crosses.
    #[inline]
    fn median_crossing(&self, de_in: u32, de_out: u32, signals: impl FnOnce() -> bool) -> f32 {
        self.median_crossing_level(de_in, de_out, self.riding_level(de_out), signals)
    }

    #[inline]
    fn median_crossing_level(&self, de_in: u32, de_out: u32, lv_out: u8, signals: impl FnOnce() -> bool) -> f32 {
        let t = &self.p;
        if !t.foot
            && t.turns
            && (t.cross_busy != 0.0 || t.cross_busy_light != 0.0)
            && lv_out == kinds::BUSY
            && crate::median_links::is_entry(self.g, de_in, de_out)
        {
            self.busy_price(self.g.head(de_in), signals(), t.cross_busy_light, t.cross_busy)
        } else {
            0.0
        }
    }

    #[inline(always)]
    fn busy_junction_from_arms(
        &self,
        ctx: BusyJunctionCtx<'_>,
        signals: impl FnOnce() -> bool,
        mut arm_info: impl FnMut(usize, u32) -> (u8, bool, f32),
    ) -> f32 {
        let p = &self.p;
        let (mut left, mut right) = (false, false);
        for (k, &arc) in ctx.arcs.iter().enumerate() {
            if arc >> 1 == ctx.incoming >> 1 || arc >> 1 == ctx.outgoing >> 1 {
                continue;
            }
            let (lv, is_ring, off) = arm_info(k, arc);
            if lv != kinds::BUSY {
                continue;
            }
            if ctx.ring {
                if !is_ring {
                    return self.busy_price(ctx.v, signals(), p.through_busy_light, p.through_busy);
                }
            } else {
                right |= (45.0..=135.0).contains(&off);
                left |= (-135.0..=-45.0).contains(&off);
            }
        }
        if left && right {
            self.busy_price(ctx.v, signals(), p.through_busy_light, p.through_busy)
        } else {
            0.0
        }
    }

    /// A through junction uses the existing straight crossing's arm angles.
    /// On a roundabout, count a busy non-roundabout arm at any angle, once
    /// per node, only while continuing on the ring. Entry and exit never
    /// qualify. Protected directions ride apart from the junction's traffic.
    #[inline]
    fn busy_junction(&self, incoming: u32, outgoing: u32, signals: bool) -> f32 {
        let (g, p) = (self.g, &self.p);
        if p.foot || !p.turns || (p.through_busy == 0.0 && p.through_busy_light == 0.0) {
            return 0.0;
        }
        let (lv_in, infra_in, flags_in, _) = g.way_turn_arm_of(incoming);
        let (lv_out, infra_out, flags_out, _) = g.way_turn_arm_of(outgoing);
        if self.protected_infra(infra_in, incoming) || self.protected_infra(infra_out, outgoing) {
            return 0.0;
        }
        let ring_in = flags_in & graph::W_ROUNDABOUT != 0;
        let ring_out = flags_out & graph::W_ROUNDABOUT != 0;
        if ring_in != ring_out {
            return 0.0;
        }
        let ring = ring_in && ring_out;
        let before = g.bearing_in(incoming);
        if !ring && (lv_in != kinds::BUSY || lv_out != kinds::BUSY || angle_delta(before, g.bearing_out(outgoing)).abs() >= 30.0) {
            return 0.0;
        }
        let v = g.head(incoming);
        let arcs = g.out_arcs(v);
        self.busy_junction_from_arms(
            BusyJunctionCtx {
                v,
                incoming,
                outgoing,
                ring,
                arcs,
            },
            || signals,
            |_, arc| {
                let (lv, _, flags, _) = g.way_turn_arm_of(arc);
                if lv != kinds::BUSY {
                    return (lv, false, 0.0);
                }
                let is_ring = flags & graph::W_ROUNDABOUT != 0;
                let off = if ring { 0.0 } else { angle_delta(before, g.bearing_out(arc)) };
                (lv, is_ring, off)
            },
        )
    }

    /// `busy_junction` for departure `out.index` of a junction `turns_from_allowed`
    /// has read (`Arrival`): the same price to the bit, from the arms'
    /// headings and levels already worked out, reading the lights only
    /// where it charges.
    #[inline]
    fn busy_junction_at(&self, at: &Arrival, out: OutgoingArm, signals: impl FnOnce() -> bool) -> f32 {
        let p = &self.p;
        if at.arcs.len() <= 2 || p.foot || !p.turns || (p.through_busy == 0.0 && p.through_busy_light == 0.0) || at.protected_in || out.protected {
            return 0.0;
        }
        let outgoing = at.arcs[out.index];
        if at.ring_in != out.ring {
            return 0.0;
        }
        let ring = at.ring_in;
        // `info`'s heading is `angle_delta` of the stored bearings, to the bit
        // (`bearing_delta`), and protected directions have returned above,
        // so each level is the direction's riding level.
        if !ring && (at.lv_in != kinds::BUSY || out.lv != kinds::BUSY || at.info[out.index].0.abs() >= 30.0) {
            return 0.0;
        }
        self.busy_junction_from_arms(
            BusyJunctionCtx {
                v: at.v,
                incoming: at.de_in,
                outgoing,
                ring,
                arcs: at.arcs,
            },
            signals,
            |k, _| (at.info[k].1, at.arm_flags[k][1] & graph::W_ROUNDABOUT != 0, at.info[k].0),
        )
    }

    /// A busy crossing's price at junction v: lit, stopped, or neither.
    fn busy_price(&self, v: u32, signals: bool, lit: f32, unlit: f32) -> f32 {
        if signals {
            lit
        } else if bit(&self.bike_stops.0, v) {
            unlit * self.p.cross_stop_all_factor
        } else if bit(&self.bike_stops.1, v) {
            unlit * self.p.cross_stop_approach_factor
        } else {
            unlit
        }
    }

    /// A street's line separates the approach and departure, even at an
    /// oblique junction, a T, or where a path meets its crosswalk. Joining or
    /// leaving the busy carriageway keeps the separate across-traffic cost.
    fn bike_crossing(&self, v: u32, de_in: u32, de_out: u32) -> f32 {
        let (g, t) = (self.g, &self.p);
        let lv_in = self.riding_level(de_in);
        let lv_out = self.riding_level(de_out);
        if lv_in == kinds::BUSY || lv_out == kinds::BUSY {
            return 0.0;
        }
        let before = g.bearing_in(de_in);
        let turn = angle_delta(before, g.bearing_out(de_out));
        let crossed = g
            .out_arcs(v)
            .iter()
            .filter_map(|&a| {
                if a >> 1 == de_in >> 1 || a >> 1 == de_out >> 1 {
                    return None;
                }
                let lv = g.way_level_of(a);
                if lv != kinds::BUSY {
                    return None;
                }
                let b = g.bearing_out(a);
                let incoming = angle_delta(before, b);
                crosses_busy_line(incoming, turn).then_some(lv)
            })
            .max()
            .unwrap_or(kinds::QUIET);
        let signals = self.turn_signals(v, de_in, de_out);
        match crossed {
            kinds::BUSY => self.busy_price(v, signals, t.cross_busy_light, t.cross_busy),
            _ => 0.0,
        }
    }

    /// Motorway arms responsible for an actual junction crossing charge.
    /// Sided walks use search::sides::crossed_arms instead.
    pub fn ramp_crossing_arms(&self, incoming: u32, outgoing: u32) -> Vec<u32> {
        let (g, p) = (self.g, &self.p);
        if !g.car_roads || !p.turns || outgoing == incoming ^ 1 {
            return Vec::new();
        }
        let v = g.head(incoming);
        let signals = self.turn_signals(v, incoming, outgoing);
        let before = g.bearing_in(incoming);
        let delta = angle_delta(before, g.bearing_out(outgoing));
        let context = !p.alleycat && g.same_street_context(incoming, outgoing);
        let bike = !context && !p.foot && p.bike_crossings && self.bike_crossing(v, incoming, outgoing) > 0.0;
        let walked = if context { 0.0 } else { self.walk_crossing(v, incoming, outgoing) };
        let path = |a| {
            let w = g.way_hot_of(a);
            w.rc().is_path() || w.has2(graph::W2_CROSSING)
        };
        let walk = walked > 0.0 && path(incoming) && path(outgoing);
        let through = self.busy_junction(incoming, outgoing, signals) > 0.0;
        let straight = !context
            && walked <= 0.0
            && delta.abs() < 30.0
            && (p.foot || !p.bike_crossings)
            && self.riding_level(incoming) != kinds::BUSY
            && self.riding_level(outgoing) != kinds::BUSY
            && [-1.0, 1.0].iter().all(|side| {
                g.out_arcs(v).iter().any(|&a| {
                    let off = angle_delta(before, g.bearing_out(a)) * side;
                    a >> 1 != incoming >> 1 && a >> 1 != outgoing >> 1 && g.way_level_of(a) == kinds::BUSY && (45.0..=135.0).contains(&off)
                })
            });
        let ring_in = g.way_has_flag_of(incoming, graph::W_ROUNDABOUT);
        g.out_arcs(v)
            .iter()
            .copied()
            .filter(|&a| {
                if g.way_rc_of(a) != kinds::RoadClass::Motorway || a >> 1 == incoming >> 1 || a >> 1 == outgoing >> 1 {
                    return false;
                }
                let off = angle_delta(before, g.bearing_out(a));
                (bike && crosses_busy_line(off, delta)) || walk || ((through || straight) && (ring_in || (45.0..=135.0).contains(&off.abs())))
            })
            .collect()
    }

    pub fn turn(&self, de_in: u32, de_out: u32) -> f32 {
        if self.car {
            return self.car_turn(de_in, de_out);
        }
        let g = self.g;
        let v = g.head(de_in);
        if g.node_flags[v as usize] & self.blocks() != 0 && !self.gate_opens(v, de_in, de_out) {
            return INF;
        }
        let t = &self.p;
        if !t.foot && g.node_flags[v as usize] & u32::from(kinds::N_TURN_BAN) != 0 && g.turn_bans.binary_search(&[de_in, de_out]).is_ok() {
            return INF;
        }
        if de_out == de_in ^ 1 {
            return t.u_turn;
        }
        if !t.turns {
            return 0.0;
        }
        if !t.alleycat && g.same_street_context(de_in, de_out) {
            let signals = self.turn_signals(v, de_in, de_out);
            return self.median_crossing(de_in, de_out, || signals) + self.busy_junction(de_in, de_out, signals);
        }
        let walked = self.walk_crossing(v, de_in, de_out);
        if walked > 0.0 {
            return walked;
        }
        let delta = angle_delta(g.bearing_in(de_in), g.bearing_out(de_out)); // + is right
        let a = delta.abs();
        let signals = self.turn_signals(v, de_in, de_out);
        // The traffic we ride in, and the roads', which a turn across them crosses.
        let (road_in, infra_in, _, _, flags3_in) = g.way_turn_in_of(de_in);
        let (road_out, infra_out, _, _) = g.way_turn_arm_of(de_out);
        let lv_in = if self.protected_infra(infra_in, de_in) { kinds::QUIET } else { road_in };
        let lv_out = if self.protected_infra(infra_out, de_out) { kinds::QUIET } else { road_out };
        let mut cost = if t.bike_crossings && !t.foot {
            self.bike_crossing(v, de_in, de_out)
        } else {
            0.0
        };
        if !t.foot && lv_in != kinds::BUSY && lv_out == kinds::BUSY {
            cost += t.enter_busy;
        }
        if a >= 30.0 {
            cost += if delta > 0.0 { t.right } else { t.left };
            if a >= 120.0 {
                cost += t.sharp_extra;
            }
            // Across traffic (left, or right where traffic drives on the
            // left): onto a busy street, or off one.
            if across_traffic(delta, flags3_in & graph::W3_LEFT_HAND != 0) && (road_in == kinds::BUSY || road_out == kinds::BUSY) {
                cost += self.busy_price(v, signals, t.left_across_busy_light, t.left_across_busy);
            }
        } else {
            // Straight on: is there a busy street across our way here? Across
            // means on both sides: passing the end of one (a T) isn't crossing it.
            let (mut left, mut right) = (kinds::QUIET, kinds::QUIET);
            let din = de_in >> 1;
            let dout = de_out >> 1;
            for &arc in g.out_arcs(v) {
                let e = arc >> 1;
                if e == din || e == dout {
                    continue;
                }
                let lv = g.way_level_of(arc);
                let off = angle_delta(g.bearing_in(de_in), g.bearing_out(arc));
                if (45.0..=135.0).contains(&off) {
                    right = right.max(lv);
                } else if (-135.0..=-45.0).contains(&off) {
                    left = left.max(lv);
                }
            }
            let worst = left.min(right);
            if worst == kinds::BUSY && lv_in != kinds::BUSY && lv_out != kinds::BUSY && (!t.bike_crossings || t.foot) {
                cost += self.busy_price(v, signals, t.cross_busy_light, t.cross_busy);
            } else if worst == kinds::MODERATE && lv_in == kinds::QUIET && lv_out == kinds::QUIET && !signals && cost == 0.0 {
                cost += t.cross_moderate;
            }
        }
        cost + self.median_crossing_level(de_in, de_out, lv_out, || signals) + self.busy_junction(de_in, de_out, signals)
    }
}

/// A search-local fast reader for `(weight, seconds)` on one `Metric`.
// Keep `Paged` unboxed to avoid a per-search heap allocation on the hot path.
#[allow(clippy::large_enum_variant)]
pub(crate) enum MetricReader<'a, 'g> {
    #[cfg(not(feature = "lazy-profile"))]
    Paged {
        m: &'a Metric<'g>,
        reader: crate::weight_cache::PageReader<'a>,
        has_ends: bool,
        has_overlay: bool,
    },
    Direct(&'a Metric<'g>),
}

impl<'a, 'g> MetricReader<'a, 'g> {
    #[inline(always)]
    pub(crate) fn is_paged(&self) -> bool {
        #[cfg(not(feature = "lazy-profile"))]
        {
            matches!(self, MetricReader::Paged { .. })
        }
        #[cfg(feature = "lazy-profile")]
        {
            false
        }
    }

    /// Direction weight, bit-for-bit identical to `Metric::weight`.
    #[inline(always)]
    pub(crate) fn weight(&mut self, de: u32) -> f32 {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged {
                m,
                reader,
                has_ends,
                has_overlay,
            } => {
                let mut w = reader.get_or(de, || m.compute(de)).0;
                if *has_ends && w == INF {
                    w = m.opened(de).0;
                }
                if *has_overlay && let Some(o) = &m.overlay {
                    w += o.penalty(de >> 1);
                }
                w
            }
            MetricReader::Direct(m) => m.weight(de),
        }
    }

    /// `(weight, seconds)` bit-for-bit identical to `Metric::weight_and_seconds`.
    #[inline(always)]
    pub(crate) fn weight_and_seconds(&mut self, de: u32) -> (f32, f32) {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged {
                m,
                reader,
                has_ends,
                has_overlay,
            } => {
                let (mut w, mut s) = reader.get_or(de, || m.compute(de));
                if *has_ends && (w == INF || s == INF) {
                    let opened = m.opened(de);
                    if w == INF {
                        w = opened.0;
                    }
                    if s == INF {
                        s = opened.1;
                    }
                }
                if *has_overlay && let Some(o) = &m.overlay {
                    w += o.penalty(de >> 1);
                }
                (w, s)
            }
            MetricReader::Direct(m) => m.weight_and_seconds(de),
        }
    }

    #[inline(always)]
    pub(crate) fn usable(&mut self, de: u32) -> bool {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged { .. } => self.weight_and_seconds(de).0.is_finite(),
            MetricReader::Direct(m) => m.usable(de),
        }
    }

    #[inline(always)]
    pub(crate) fn seconds(&mut self, de: u32) -> f32 {
        match self {
            #[cfg(not(feature = "lazy-profile"))]
            MetricReader::Paged { m, reader, has_ends, .. } => {
                let s = reader.get_or(de, || m.compute(de)).1;
                if *has_ends && s == INF { m.opened(de).1 } else { s }
            }
            MetricReader::Direct(m) => m.seconds(de),
        }
    }
}
