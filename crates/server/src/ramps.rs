//! Optional ramp crossings: model-priced mouths and ruler hit grouping.
use super::*;
use crate::shape::{Crossing, round5};
use sidewinder_core::graph;
use sidewinder_core::kinds as tags;
use sidewinder_core::route::Route;

/// Model-priced motorway arms, including sided walking corners which have
/// no centreline intersection. Geometric hits are added after simplification.
pub(super) fn junctions(g: &Graph, m: &Metric, r: &Route, index: &CrossingIndex) -> Vec<Crossing> {
    let mut out = Vec::new();
    for k in 1..r.pieces.len() {
        let (a, b) = (r.pieces[k - 1].de, r.pieces[k].de);
        if r.pieces[k - 1].len <= 0.0 || r.pieces[k].len <= 0.0 {
            continue;
        }
        let arms = if !r.sides.is_empty() && (sidewinder_core::search::sides::sided(g, a) || sidewinder_core::search::sides::sided(g, b)) {
            sidewinder_core::search::sides::crossed_arms(g, m, a, r.sides[k - 1], b, r.sides[k])
        } else {
            m.ramp_crossing_arms(a, b)
        };
        let v = g.head(a);
        let light = m.turn_signals(v, a, b);
        for arm in arms.into_iter().filter(|&a| g.way_of(a).rc() == tags::RoadClass::Motorway) {
            out.push(Crossing {
                index: r.piece_first[k],
                coord: g.coord(v).map(round5),
                street: g.name(g.way_of(arm).name).into(),
                light,
                stop: if light { None } else { index.stop_at(g, v) },
                kind: "cross",
                facts: sidewinder_core::crossings::way_facts(g, arm),
                ramp: Some(sidewinder_core::crossings::ramp_details(g, arm & !1)),
                ramp_junction: true,
            });
        }
    }
    out
}

pub(super) fn group(cross: Vec<Crossing>, line: &[[f64; 2]]) -> Vec<Crossing> {
    // Group only the additional ramp entries. Original street crossings
    // keep their fields and order, even at the same junction.
    let mut cum = vec![0.0];
    for w in line.windows(2) {
        cum.push(cum.last().unwrap() + graph::haversine(w[0], w[1]));
    }
    let along = |c: &Crossing| {
        let lo = c.index.saturating_sub(1);
        let hi = (c.index + 1).min(line.len() - 1);
        (lo..hi)
            .map(|i| {
                let length = cum[i + 1] - cum[i];
                let kx = c.coord[1].to_radians().cos() * 111320.0;
                let a = [
                    sidewinder_core::geo::longitude_delta(line[i][0], line[i + 1][0]) * kx,
                    (line[i + 1][1] - line[i][1]) * 110540.0,
                ];
                let q = [
                    sidewinder_core::geo::longitude_delta(line[i][0], c.coord[0]) * kx,
                    (c.coord[1] - line[i][1]) * 110540.0,
                ];
                let t = ((q[0] * a[0] + q[1] * a[1]) / (a[0] * a[0] + a[1] * a[1]).max(1e-12)).clamp(0.0, 1.0);
                ((q[0] - t * a[0]).hypot(q[1] - t * a[1]), cum[i] + t * length)
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map_or(cum[c.index], |p| p.1)
    };
    let (mut additional, mut ordinary): (Vec<_>, Vec<_>) = cross.into_iter().partition(|c| c.ramp.is_some());
    let mut positioned: Vec<_> = additional
        .drain(..)
        .map(|c| {
            let at = along(&c);
            (c, at)
        })
        .collect();
    positioned.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut grouped: Vec<(Crossing, f64)> = Vec::new();
    for (c, position) in positioned {
        let same = grouped.iter_mut().rev().take_while(|(_, at)| position - *at <= 2.0).find(|(p, at)| {
            let (r, q) = (c.ramp.as_ref().unwrap(), p.ramp.as_ref().unwrap());
            q.way == r.way
                && q.road == r.road
                && q.ref_ == r.ref_
                && q.ramp == r.ramp
                && p.street == c.street
                && (position - *at).abs() <= 2.0
                && graph::haversine(p.coord, c.coord) <= 2.0
        });
        if let Some((previous, _)) = same {
            // A model-priced mouth knows this movement's own control. A
            // geometric hit's nearby light must not erase its unlit charge.
            if c.ramp_junction && !previous.ramp_junction {
                previous.light = c.light;
                previous.stop = c.stop;
            } else if !previous.ramp_junction {
                previous.light |= c.light;
                previous.stop = if previous.light {
                    None
                } else if previous.stop == Some("all") || c.stop == Some("all") {
                    Some("all")
                } else {
                    previous.stop.or(c.stop)
                };
            }
            previous.ramp_junction |= c.ramp_junction;
        } else {
            grouped.push((c, position));
        }
    }
    ordinary.extend(grouped.into_iter().map(|p| p.0));
    ordinary.sort_by_key(|c| c.index);
    ordinary
}

/// Price one connected matched line, including any mid-stretch reversals,
/// without letting artificial run boundaries change the walking side.
pub(super) fn walking_sides(g: &Graph, m: &Metric, runs: &mut [sidewinder_core::matching::Run]) {
    let Some(first) = runs.first() else {
        return;
    };
    let routes: Vec<_> = runs.iter().map(|r| &r.route).collect();
    if let Some(found) = sidewinder_core::search::sides::along_routes(g, m, &routes, &first.start, &runs.last().unwrap().end) {
        let mut offset = 0;
        for run in runs {
            let end = offset + run.route.pieces.len();
            run.route.sides = found.sides[offset..end].to_vec();
            offset = end;
        }
    }
}

#[cfg(test)]
mod tests;
