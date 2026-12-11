//! Short busy links between opposed one-way carriageways (#43).
use crate::cost::{angle_delta, bike_usable};
use crate::graph::{self, Graph};
use crate::kinds::BUSY;

/// A candidate beginning at a junction, in the direction `first` travels.
/// Kept public for offline map audits; search uses only `is_entry`.
pub struct Candidate {
    pub last: u32,
    pub length: f32,
    pub through_road: bool,
}

/// A carriageway's travel bearing at the node where outward arc `a` starts.
/// Bike access flags must allow riding exactly one direction (pushing back
/// against a one-way does not make it two-way). Use the departing tangent
/// when riding out, and the arriving tangent of the reverse arc when riding in.
fn carriageway(g: &Graph, a: u32) -> Option<f64> {
    let w = g.way_hot_of(a);
    let fwd = w.has(graph::W_BIKE_FWD);
    let bwd = w.has(graph::W_BIKE_BWD);
    if w.level() != BUSY || !w.has(graph::W_BIKE) || fwd == bwd {
        return None;
    }
    let out = if a & 1 == 0 { fwd } else { bwd };
    let travel = if out { a } else { a ^ 1 };
    bike_usable(g, travel).then(|| if out { g.bearing_out(a) } else { g.bearing_in(a ^ 1) })
}

/// Examine a maximal busy chain from its first junction, never more than
/// 40 m or past its next junction. Degree ignores car-only arms except trunks;
/// other directions a bike cannot ride still count. No allocations or graph scan.
pub fn candidate(g: &Graph, first: u32) -> Option<Candidate> {
    let (first_he, first_w) = g.edge_and_way_hot(first);
    let first_len = first_he.len;
    if !first_len.is_finite() || first_len > 40.0 || first_w.level() != BUSY {
        return None;
    }
    let u = if first & 1 == 0 { first_he.from } else { first_he.to };
    if g.out_arcs(u)
        .iter()
        .filter(|&&a| !(g.car_roads && g.way_hot_of(a).is_car_only_non_trunk()))
        .count()
        <= 2
    {
        return None;
    }
    let mut last = first;
    let mut length = 0.0f64;
    loop {
        let (he, w) = g.edge_and_way_hot(last);
        if w.level() != BUSY {
            return None;
        }
        length += f64::from(he.len);
        if !length.is_finite() || length > 40.0 {
            return None;
        }
        let v = if last & 1 == 0 { he.to } else { he.from };
        // Also terminates zero-length loops returning to the first junction.
        if v == u {
            return None;
        }
        let arms = || {
            g.out_arcs(v)
                .iter()
                .copied()
                .filter(|&a| !(g.car_roads && g.way_hot_of(a).is_car_only_non_trunk()))
        };
        if arms().count() != 2 {
            break;
        }
        last = arms().find(|&a| a != last ^ 1)?;
    }
    let v = g.head(last);
    let opposed = g.out_arcs(u).iter().copied().filter(|&a| a != first).any(|a| {
        carriageway(g, a).is_some_and(|before| {
            g.out_arcs(v)
                .iter()
                .copied()
                .filter(|&b| b != last ^ 1)
                .any(|b| carriageway(g, b).is_some_and(|after| angle_delta(before, after).abs() >= 135.0))
        })
    });
    if !opposed {
        return None;
    }
    // Continue the chain outward beyond each endpoint using its arriving
    // tangent: reverse(first) at u, last at v. A continuation is geometric,
    // independent of access, within 30 degrees inclusive. Exclude every
    // one-way carriageway candidate, not just the opposed pair found above:
    // a junction box's curved corners meet its links at shallow angles
    // (Delhi's 77885886, #43).
    let continues = |arriving: u32| {
        g.out_arcs(g.head(arriving)).iter().copied().any(|a| {
            if a == arriving ^ 1 {
                return false;
            }
            let w = g.way_hot_of(a);
            !(g.car_roads && w.is_car_only_non_trunk())
                && w.level() == BUSY
                && carriageway(g, a).is_none()
                && angle_delta(g.bearing_in(arriving), g.bearing_out(a)).abs() <= 30.0
        })
    };
    Some(Candidate {
        last,
        length: length as f32,
        through_road: continues(first ^ 1) && continues(last),
    })
}

#[inline]
pub(crate) fn is_entry(g: &Graph, incoming: u32, outgoing: u32) -> bool {
    // At an internal degree-two node, both busy stretches are in the same
    // chain. At an endpoint only the chain's own reverse is not an entry.
    let len = g.edge_len((outgoing >> 1) as usize);
    incoming >> 1 != outgoing >> 1
        && len.is_finite()
        && len <= 40.0
        && !along_its_road(g, incoming, outgoing)
        && candidate(g, outgoing).is_some_and(|c| !c.through_road)
}

/// Riding on along a named busy road into a link of the same name: where two
/// divided roads meet, each side of the junction's box carries one road's
/// carriageway through, joining the other road's carriageways as a median
/// link would. Its name distinguishes riding along that road from entering
/// a median crossing. A through-junction charge is decided separately.
fn along_its_road(g: &Graph, incoming: u32, outgoing: u32) -> bool {
    let wa = g.edge_way((incoming >> 1) as usize);
    let wb = g.edge_way((outgoing >> 1) as usize);
    g.way_hot(wa).level() == BUSY && g.same_nonempty_name(wa, wb)
}
