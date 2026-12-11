//! The map's bike layer, straight from the graph: every way with bike
//! infrastructure in either direction, with the labels routing uses and
//! reports in a route's `infra` (`WayInfo::infra_for`), so the lanes drawn on
//! a client's map are exactly the ones its routes count (#82).
//!
//! One JSON object per line, ordered by OSM way id:
//!
//! ```json
//! {"id":123,"name":"Grand Boulevard","forward":"paint","backward":null,
//!  "ride_forward":true,"ride_backward":true,"coords":[[-90.2345678,38.6123456],...]}
//! ```
//!
//! `forward` is travel along the way as drawn in OSM, `backward` against it;
//! a label is `path`, `protected`, `paint`, `sharrow` or null. `ride_*` says
//! whether the bike model lets a rider ride that way (not push). Coordinates
//! are the way's own points, in order, at OSM's seven decimals. Which side of
//! the street a lane is on isn't in the graph, so it isn't here.
//!
//! The first line is `{"meta": ...}`: the graph's build facts and this
//! engine's version. Memory is the graph's mapping plus four bytes per
//! stretch with infrastructure; nothing else grows with the map.

use crate::graph::{Graph, W_BIKE, W_BIKE_BWD, W_BIKE_FWD};
use crate::kinds::{INFRA_NAMES, INFRA_NONE};
use anyhow::Result;
use std::io::Write;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Ways written (a way in several pieces counts once).
    pub ways: usize,
    /// Lines written beyond one per way: ways the graph holds in more than
    /// one unconnected piece (an extract that cut through them).
    pub extra_pieces: usize,
    pub stretches: usize,
    pub points: usize,
}

/// One line of the layer: a way, or one piece of a way the graph holds in
/// several.
#[derive(Debug, Clone)]
pub struct Record<'g> {
    pub id: i64,
    pub name: &'g str,
    pub forward: Option<&'static str>,
    pub backward: Option<&'static str>,
    pub ride_forward: bool,
    pub ride_backward: bool,
    /// The way's points, OSM's seven decimals as integers.
    pub coords: Vec<[i32; 2]>,
}

/// The layer's lines, in the export's order (by OSM id), worked out on
/// every core; the map-layer tiles read these (`sidewinder map-tiles`).
pub fn records(g: &Graph) -> (Vec<Record<'_>>, Stats) {
    use rayon::prelude::*;
    let has = |e: u32| {
        let w = g.way_of(e * 2);
        w.infra_for(false) != INFRA_NONE || w.infra_for(true) != INFRA_NONE
    };
    let mut edges: Vec<u32> = (0..g.n_edges() as u32).into_par_iter().filter(|&e| has(e)).collect();
    // By OSM id, as an OSM export lists ways; then by the graph's way, so two
    // records for one id stay apart.
    edges.par_sort_unstable_by_key(|&e| {
        let way = g.edge_way(e as usize);
        (g.way_cold(way).osm_id(), way, e)
    });
    let groups: Vec<&[u32]> = edges.chunk_by(|&a, &b| g.edge_way(a as usize) == g.edge_way(b as usize)).collect();
    let per_way: Vec<(Vec<Record<'_>>, usize, usize)> = groups
        .par_iter()
        .map(|group| {
            let way = g.edge_way(group[0] as usize);
            let w = g.way_info(way);
            let pieces = trails(g, group);
            let label = |against: bool| match w.infra_for(against) {
                INFRA_NONE => None,
                k => Some(INFRA_NAMES.get(k as usize).copied().unwrap_or("")),
            };
            let ride = |flag: u8| w.has(W_BIKE) && w.has(flag);
            let extra = pieces.len() - 1;
            let records = pieces
                .into_iter()
                .map(|piece| {
                    let mut coords = Vec::new();
                    for (i, &e) in piece.iter().enumerate() {
                        let pts = g.edge_points(e as usize);
                        coords.extend(pts[usize::from(i > 0)..].iter().map(|p| [p[0], p[1]]));
                    }
                    Record {
                        id: w.osm_id,
                        name: g.name(w.name),
                        forward: label(false),
                        backward: label(true),
                        ride_forward: ride(W_BIKE_FWD),
                        ride_backward: ride(W_BIKE_BWD),
                        coords,
                    }
                })
                .collect();
            (records, group.len(), extra)
        })
        .collect();
    let mut stats = Stats::default();
    let mut out = Vec::new();
    for (records, stretches, extra) in per_way {
        stats.ways += 1;
        stats.stretches += stretches;
        stats.extra_pieces += extra;
        stats.points += records.iter().map(|r| r.coords.len()).sum::<usize>();
        out.extend(records);
    }
    (out, stats)
}

/// Writes the layer. See the module's notes for the format.
pub fn export(g: &Graph, out: &mut impl Write) -> Result<Stats> {
    let (records, stats) = records(g);
    let meta = serde_json::json!({"meta": {"graph": g.meta(), "engine": env!("CARGO_PKG_VERSION"), "format": 1}});
    writeln!(out, "{meta}")?;
    let mut line = String::new();
    let label = |k: Option<&str>| match k {
        None => "null".to_string(),
        Some(k) => format!("\"{k}\""),
    };
    for r in &records {
        line.clear();
        line.push_str(&format!(
            "{{\"id\":{},\"name\":{},\"forward\":{},\"backward\":{},\"ride_forward\":{},\"ride_backward\":{},\"coords\":[",
            r.id,
            serde_json::to_string(r.name)?,
            label(r.forward),
            label(r.backward),
            r.ride_forward,
            r.ride_backward,
        ));
        for (i, p) in r.coords.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            line.push('[');
            push_deg(&mut line, p[0]);
            line.push(',');
            push_deg(&mut line, p[1]);
            line.push(']');
        }
        line.push_str("]}\n");
        out.write_all(line.as_bytes())?;
    }
    out.flush()?;
    Ok(stats)
}

/// Seven decimals exactly, as OSM stores and osmium prints them, so a reader
/// parses the same number either way.
fn push_deg(s: &mut String, v: i32) {
    let v = i64::from(v);
    if v < 0 {
        s.push('-');
    }
    let a = v.unsigned_abs();
    s.push_str(&format!("{}.{:07}", a / 10_000_000, a % 10_000_000));
}

/// A way's stretches put back in order along it. Every stretch runs the way's
/// direction, so the way is a trail through its own stretches: Hierholzer's
/// walk from its start (the junction with one more stretch leaving than
/// arriving; any, for a closed way) finds one. Where the graph lacks part of
/// the way, the walk breaks into the connected pieces left.
pub fn trails(g: &Graph, group: &[u32]) -> Vec<Vec<u32>> {
    let from = |e: u32| g.edge_from(e as usize);
    let to = |e: u32| g.edge_to(e as usize);
    if group.len() == 1 {
        return vec![group.to_vec()];
    }
    // Stretches by their start, in a stable order.
    let mut out: Vec<u32> = group.to_vec();
    out.sort_unstable_by_key(|&e| (from(e), e));
    let starts: Vec<u32> = out.iter().map(|&e| from(e)).collect();
    let mut used = vec![false; out.len()];
    let mut next_free = vec![0usize; out.len()];
    let first_of = |v: u32| starts.partition_point(|&s| s < v);
    let mut balance: std::collections::BTreeMap<u32, i64> = std::collections::BTreeMap::new();
    for &e in group {
        *balance.entry(from(e)).or_default() += 1;
        *balance.entry(to(e)).or_default() -= 1;
    }
    let mut left = out.len();
    let mut walk: Vec<u32> = Vec::with_capacity(out.len());
    while left > 0 {
        // Prefer a start with more leaving than arriving, then any unused.
        let unused_from = |v: u32, used: &[bool]| {
            let i = first_of(v);
            (i..out.len()).take_while(|&j| starts[j] == v).any(|j| !used[j])
        };
        let start = balance
            .iter()
            .find(|&(&v, &b)| b > 0 && unused_from(v, &used))
            .map(|(&v, _)| v)
            .unwrap_or_else(|| starts[used.iter().position(|u| !u).unwrap()]);
        let mut stack: Vec<(u32, Option<u32>)> = vec![(start, None)];
        let mut circuit: Vec<u32> = Vec::new();
        while let Some(&(v, via)) = stack.last() {
            let i = first_of(v);
            let mut j = i.max(next_free.get(i).copied().unwrap_or(i));
            while j < out.len() && starts[j] == v && used[j] {
                j += 1;
            }
            if i < out.len() {
                next_free[i] = j;
            }
            if j < out.len() && starts[j] == v {
                used[j] = true;
                left -= 1;
                stack.push((to(out[j]), Some(out[j])));
            } else {
                stack.pop();
                if let Some(e) = via {
                    circuit.push(e);
                }
            }
        }
        circuit.reverse();
        walk.extend(circuit);
    }
    // Split wherever consecutive stretches don't meet: each piece is a trail.
    let mut pieces: Vec<Vec<u32>> = Vec::new();
    for e in walk {
        match pieces.last_mut() {
            Some(p) if to(*p.last().unwrap()) == from(e) => p.push(e),
            _ => pieces.push(vec![e]),
        }
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kinds::INFRA_PATH;
    use crate::test_support::Network;

    fn lines(g: &Graph) -> (Vec<serde_json::Value>, Stats) {
        let mut out = Vec::new();
        let stats = export(g, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        (text.lines().skip(1).map(|l| serde_json::from_str(l).unwrap()).collect(), stats)
    }

    /// One way through every stretch, given in a muddled order.
    fn one_way(nodes: &[[i32; 2]], stretches: &[(u32, u32)]) -> Graph {
        let mut n = Network::new(nodes);
        for &(a, b) in stretches {
            n.edge(a, b).way.infra = INFRA_PATH;
        }
        let mut g = n.build();
        if let crate::graph::GraphLayout::V4 { edge_way, .. } = &mut g.layout {
            *edge_way = Box::leak(vec![0; stretches.len()].into_boxed_slice());
        }
        g
    }

    fn whole_degrees(way: &serde_json::Value) -> Vec<[i64; 2]> {
        let c = way["coords"].as_array().unwrap();
        c.iter().map(|p| [p[0].as_f64().unwrap() as i64, p[1].as_f64().unwrap() as i64]).collect()
    }

    #[test]
    fn a_way_that_crosses_itself_comes_back_whole_and_in_order() {
        let nodes: Vec<[i32; 2]> = (0..4).map(|i| [i * 10_000_000, (i % 2) * 10_000_000]).collect();
        // 0 -> 1 -> 2 -> 1 -> 3, through junction 1 twice.
        let g = one_way(&nodes, &[(1, 3), (2, 1), (0, 1), (1, 2)]);
        let (ways, stats) = lines(&g);
        assert_eq!((stats.ways, stats.extra_pieces, stats.points), (1, 0, 5));
        let at = |i: usize| [i64::from(nodes[i][0]) / 10_000_000, i64::from(nodes[i][1]) / 10_000_000];
        assert_eq!(whole_degrees(&ways[0]), [0, 1, 2, 1, 3].map(at));
    }

    #[test]
    fn a_way_the_graph_holds_in_pieces_gives_each_piece() {
        let nodes: Vec<[i32; 2]> = (0..5).map(|i| [i * 10_000_000, 0]).collect();
        let g = one_way(&nodes, &[(3, 4), (1, 2), (0, 1)]);
        let (ways, stats) = lines(&g);
        assert_eq!((stats.ways, stats.extra_pieces), (1, 1));
        assert_eq!(whole_degrees(&ways[0]), [[0, 0], [1, 0], [2, 0]]);
        assert_eq!(whole_degrees(&ways[1]), [[3, 0], [4, 0]]);
    }

    #[test]
    fn coordinates_keep_seven_decimals_and_sign() {
        let mut s = String::new();
        for v in [-900_000_001, 5, -5, 0, 1_800_000_000] {
            push_deg(&mut s, v);
            s.push(' ');
        }
        assert_eq!(s, "-90.0000001 0.0000005 -0.0000005 0.0000000 180.0000000 ");
    }
}
