//! Private streets for riders (#92; docs/DRIVING.md, "Step 9, as built").
//!
//! A street whose only bar to a bike, or to a walker, is `private` access
//! (a gated community's streets, mostly) is ends-only for that mode: a trip
//! may use it only in the ends-only area its start or its destination is in,
//! and Alleycat anywhere. A gate that's closed to the mode only because it's
//! private passes into the area it leads to on the same terms.
//!
//! The map keeps today's facts for these ways, closed to riders, so an older
//! binary sees today's network. The opened facts and the areas are optional
//! sections (`Graph::rider_ways` and the rest), read only on a map marked
//! `rider_ends` whose landmarks and hierarchy weights were worked out on the
//! opened network (`rule`): a bound on the opened network is a
//! lower bound for every search on a part of it, including an older
//! binary's on today's network. Everything here is read through a metric's
//! view (`cost::Metric::with_rider_view`), a request's own, never through
//! the weights every request on a map shares.

use crate::cost::Metric;
use crate::graph::{self, Graph, WayInfo};
use bytemuck::{Pod, Zeroable};

/// `RiderWay::modes`: ends-only for bikes, for walkers.
pub const RIDER_BIKE: u8 = 1;
pub const RIDER_FOOT: u8 = 2;

/// The rule a landmark file's rider sets and tiles were worked out under
/// (its index's `rider_ends`): the opened network.
pub const RULES: u64 = 1;

/// A street's rider facts with its `private` access lifted, for the modes
/// it's ends-only for. The rest of the way's facts are its `WayInfo`'s.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Default, Debug, PartialEq)]
pub struct RiderWay {
    /// The way, in the graph's numbering (`edge_way`).
    pub way: u32,
    /// GraphHopper's bike priority with the street open (bikes only).
    pub bike_priority: f32,
    /// `RIDER_BIKE`, `RIDER_FOOT`.
    pub modes: u8,
    /// `W_BIKE`, `W_BIKE_FWD`, `W_BIKE_BWD` (bikes) and `W_FOOT` (walkers),
    /// as the open street has them.
    pub flags: u8,
    /// `FOOT_FWD`, `FOOT_BWD` with the street open (walkers only).
    pub foot: u8,
    /// GraphHopper's foot priority code with the street open (walkers only).
    pub foot_priority: u8,
    /// Alleycat's facts with the street open (bikes only): `W3_PRIVATE`, its
    /// one-way bits and the country's side of the road.
    pub flags3: u8,
    pub _pad: [u8; 3],
}

#[inline]
fn mode(foot: bool) -> u8 {
    if foot { RIDER_FOOT } else { RIDER_BIKE }
}

/// A way's opened rider facts, when the map has them.
pub fn rider_way(g: &Graph, way: u32) -> Option<&'static RiderWay> {
    let rows = g.rider_ways;
    rows.binary_search_by_key(&way, |r| r.way).ok().map(|i| &rows[i])
}

/// Whether a stretch is ends-only for bikes (`foot` false) or walkers.
#[inline]
pub fn ends_only(g: &Graph, e: u32, foot: bool) -> bool {
    let words = g.rider_end_bits.len() / 2;
    let at = e as usize / 32 + if foot { words } else { 0 };
    g.rider_end_bits.get(at).is_some_and(|w| w & (1 << (e % 32)) != 0)
}

/// Whether a stretch is on an island of the mode's opened network (under
/// `snap::MIN_NETWORK_EDGES` stretches), where no trip could start or end.
#[inline]
pub fn islanded(g: &Graph, e: u32, foot: bool) -> bool {
    let words = g.rider_islands.len() / 2;
    let at = e as usize / 32 + if foot { words } else { 0 };
    g.rider_islands.get(at).is_some_and(|w| w & (1 << (e % 32)) != 0)
}

/// Whether a stretch is in a bike area at all, a private street or a public
/// one behind private gates: a bit a stretch, built on first use.
#[inline]
pub fn in_bike_area(g: &Graph, e: u32) -> bool {
    let bits = g.rider_area_bits.get_or_init(|| {
        let mut bits = vec![0u32; g.n_edges().div_ceil(32)];
        for r in g.bike_ends {
            bits[r[0] as usize / 32] |= 1 << (r[0] % 32);
        }
        bits
    });
    bits.get(e as usize / 32).is_some_and(|w| w & (1 << (e % 32)) != 0)
}

/// The mode's ends-only area a stretch is in: an ends-only stretch's, or a
/// public stretch's that such stretches or private gates enclose.
pub fn area_of(g: &Graph, e: u32, foot: bool) -> Option<u32> {
    let rows = if foot { g.foot_ends } else { g.bike_ends };
    rows.binary_search_by_key(&e, |r| r[0]).ok().map(|i| rows[i][1])
}

/// A direction's way as the mode sees it with its private access lifted,
/// when the stretch is ends-only for the mode; None otherwise.
pub fn opened(g: &Graph, de: u32, foot: bool) -> Option<WayInfo> {
    let r = rider_way(g, g.edge_way[(de >> 1) as usize])?;
    if r.modes & mode(foot) == 0 {
        return None;
    }
    let mut w = *g.way_of(de);
    // A walker's facts: a walk's own, and a bike's too, which pushes against
    // a one-way where someone on foot may go (`foot=no` keeps it from it,
    // as on a public street).
    if r.modes & RIDER_FOOT != 0 {
        w.flags |= r.flags & graph::W_FOOT;
        w.foot = r.foot;
        w.foot_priority = r.foot_priority;
    }
    if !foot {
        let bike = graph::W_BIKE | graph::W_BIKE_FWD | graph::W_BIKE_BWD;
        w.flags = (w.flags & !bike) | (r.flags & bike);
        w.bike_priority = r.bike_priority;
        w.flags3 = r.flags3;
    }
    Some(w)
}

/// What a metric's view of private streets admits: every area (snapping,
/// landmarks), or a leg's own (its start's and its destination's). Alleycat
/// is admitted everywhere whatever the view says (`Metric::admits`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    everywhere: bool,
    areas: Vec<u32>,
}

impl View {
    /// Every ends-only street and passable gate open: the opened network.
    pub fn everywhere() -> View {
        View {
            everywhere: true,
            areas: Vec::new(),
        }
    }

    /// A leg's: the areas the stretches its start and its destination are on
    /// belong to. A waypoint is an end of both its legs.
    pub fn leg(m: &Metric, from: u32, to: u32) -> View {
        let foot = m.p.foot;
        let mut areas: Vec<u32> = [from, to].iter().filter_map(|&e| area_of(m.g, e, foot)).collect();
        areas.sort_unstable();
        areas.dedup();
        View { everywhere: false, areas }
    }

    /// A leg's view when it has anything to open: an end in an area, or
    /// Alleycat. None leaves the leg on today's network, exactly as before.
    pub fn for_leg(m: &Metric, from: u32, to: u32) -> Option<View> {
        if m.is_car() || !m.g.rider_ends {
            return None;
        }
        let view = View::leg(m, from, to);
        (m.p.alleycat || !view.areas.is_empty()).then_some(view)
    }

    pub fn is_everywhere(&self) -> bool {
        self.everywhere
    }

    pub fn areas(&self) -> &[u32] {
        &self.areas
    }

    #[inline]
    pub fn admits(&self, area: u32) -> bool {
        self.everywhere || self.areas.binary_search(&area).is_ok()
    }
}

/// The private-street rule each estimate a map serves was worked out under
/// (#92, #87): its landmarks' (`landmarks::Loaded::rider_ends`; `Some(None)`
/// for a file without the mark), and its hierarchy's weights'
/// (`hierarchy::Pool::rider_ends`). Each None when the map serves without it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub landmarks: Option<Option<u64>>,
    pub hierarchy: Option<u64>,
}

impl Marks {
    /// A landmark file served alone, without a hierarchy: its mark, None for
    /// a file without one. A map with no landmark file is `Marks::default()`
    /// with the hierarchy's mark, never this: an unmarked file served beside
    /// a marked hierarchy still keeps private streets closed.
    pub fn landmarks(mark: Option<u64>) -> Marks {
        Marks {
            landmarks: Some(mark),
            hierarchy: None,
        }
    }
}

/// What a map's rider rule is, given the marks of the estimates it serves
/// (`Marks`): on (`Ok(true)`) only on a map with the facts where every
/// estimate it serves, its landmarks, its hierarchy's weights or both, was
/// worked out on the opened network, the hierarchy's alone being enough;
/// off on an older map (`Ok(false)`); and off, with the reason to log, on a
/// map with the facts and an estimate that could overestimate under the
/// rule, or none that says (`Err`). A stale estimate is never served under
/// it: the map keeps today's rules.
pub fn rule(g: &Graph, marks: Marks) -> Result<bool, &'static str> {
    if !g.rider_ends {
        return Ok(false);
    }
    const UNMARKED: &str = "its landmarks weren't worked out with private streets open; private streets stay closed until `sidewinder landmarks` runs again";
    match (marks.landmarks, marks.hierarchy) {
        (Some(Some(m)), _) if m != RULES => {
            Err("its landmarks were worked out under another private-street rule; private streets stay closed until `sidewinder landmarks` runs again")
        }
        (Some(None), _) | (None, None) => Err(UNMARKED),
        (_, Some(m)) if m != RULES => Err(
            "its hierarchy's weights were customized under another private-street rule; private streets stay closed until `sidewinder hierarchy --customize` runs again",
        ),
        _ => Ok(true),
    }
}

/// Counts for logs: ways ends-only for bikes and walkers, and each mode's areas.
pub fn summary(g: &Graph) -> String {
    let ways = |m: u8| g.rider_ways.iter().filter(|r| r.modes & m != 0).count();
    let areas = |rows: &[[u32; 2]]| rows.iter().map(|r| r[1]).max().unwrap_or(0);
    format!(
        "{} streets ends-only by bike, {} on foot; {} bike areas, {} walking areas",
        ways(RIDER_BIKE),
        ways(RIDER_FOOT),
        areas(g.bike_ends),
        areas(g.foot_ends)
    )
}
