//! Resolve only the member ways of via-way restrictions, then compile their
//! forbidden sequences into a small addition to the directed search graph.
use crate::osm::{Restriction, Ways};
use anyhow::Result;
use sidewinder_core::graph::W_BIKE;
use sidewinder_core::via_bans::{Expanded, expand};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Debug)]
pub struct Stats {
    pub used: usize,
    pub except_bicycle: usize,
    pub unknown_kind: usize,
    pub malformed: usize,
    pub missing_way: usize,
    pub not_bike: usize,
    pub conditional: usize,
    pub disconnected: usize,
    pub ambiguous: usize,
}

impl Stats {
    pub fn skipped(&self) -> usize {
        self.conditional + self.except_bicycle + self.unknown_kind + self.malformed + self.missing_way + self.not_bike + self.disconnected + self.ambiguous
    }
}

/// Conditional and on-red rules need information this engine does not have.
pub fn supported(kind: &str) -> bool {
    matches!(
        kind,
        "no_left_turn" | "no_right_turn" | "no_straight_on" | "no_u_turn" | "only_left_turn" | "only_right_turn" | "only_straight_on" | "only_u_turn"
    )
}

pub struct Pending {
    paths: Vec<(bool, Vec<u32>)>,
    pub stats: Stats,
}

impl Pending {
    pub fn prepare(rs: Vec<Restriction>, ways: &Ways) -> Result<Self> {
        Self::prepare_mode(rs, ways, &[], false)
    }

    pub fn prepare_car(rs: Vec<Restriction>, ways: &Ways, cars: &[sidewinder_core::car::CarWay]) -> Result<Self> {
        Self::prepare_mode(rs, ways, cars, true)
    }

    fn prepare_mode(rs: Vec<Restriction>, ways: &Ways, cars: &[sidewinder_core::car::CarWay], car: bool) -> Result<Self> {
        let mut stats = Stats::default();
        let mut kept = Vec::new();
        let mut members = BTreeMap::new();
        for mut r in rs {
            if car {
                r.kind = r.car_kind.clone();
                r.conditional = r.car_conditional;
            }
            if car && r.conditional {
                stats.conditional += 1;
                continue;
            }
            if r.except.split(';').any(|s| {
                if car {
                    matches!(s.trim(), "motorcar" | "motor_vehicle" | "vehicle")
                } else {
                    s.trim() == "bicycle"
                }
            }) {
                stats.except_bicycle += 1;
            } else if r.conditional || !supported(&r.kind) {
                stats.unknown_kind += 1;
            } else if r.ambiguous_members || r.via_ways.is_empty() {
                stats.malformed += 1;
            } else {
                let mut ids = vec![r.from];
                ids.extend(r.via_ways);
                ids.push(r.to);
                for &id in &ids {
                    members.insert(id, None);
                }
                kept.push((r.kind.starts_with("only_"), ids));
            }
        }
        ways.each(|first, ws| {
            for (i, w) in ws.iter().enumerate() {
                if let Some(member) = members.get_mut(&w.osm_id) {
                    *member = Some((
                        (first + i) as u32,
                        if car {
                            cars[first + i].fwd > 0 || cars[first + i].bwd > 0
                        } else {
                            w.has(W_BIKE)
                        },
                    ));
                }
            }
            Ok(())
        })?;
        let mut paths = Vec::new();
        for (only, ids) in kept {
            if ids.iter().any(|id| members[id].is_none()) {
                stats.missing_way += 1;
            } else if ids.iter().any(|id| !members[id].unwrap().1) {
                stats.not_bike += 1;
            } else {
                paths.push((only, ids.iter().map(|id| members[id].unwrap().0).collect()));
            }
        }
        Ok(Self { paths, stats })
    }

    pub fn resolve(&mut self, edge_way: &[u32], first_out: &[u32], arcs: &[u32], edge_to: &[u32], first: &[u32]) -> Expanded {
        self.resolve_with(edge_way, first_out, arcs, edge_to, first, |_| true)
    }

    pub fn resolve_with(
        &mut self,
        edge_way: &[u32],
        first_out: &[u32],
        arcs: &[u32],
        edge_to: &[u32],
        first: &[u32],
        usable: impl Fn(u32) -> bool,
    ) -> Expanded {
        let head = |de: u32| {
            if de & 1 == 0 {
                edge_to[(de >> 1) as usize]
            } else {
                first.partition_point(|&e| e <= de >> 1) as u32 - 1
            }
        };
        let outgoing = |de| {
            let v = head(de) as usize;
            arcs[first_out[v] as usize..first_out[v + 1] as usize]
                .iter()
                .copied()
                .filter(|&de| usable(de))
                .collect::<Vec<_>>()
        };
        let mut members: BTreeMap<u32, Vec<u32>> = self.paths.iter().flat_map(|(_, p)| p.iter().map(|&w| (w, Vec::new()))).collect();
        for (e, w) in edge_way.iter().enumerate() {
            if let Some(edges) = members.get_mut(w) {
                edges.push(e as u32 * 2);
                edges.push(e as u32 * 2 + 1);
            }
        }
        let mut bans = Vec::new();
        for (only, ways) in &self.paths {
            let result = sequence(ways, &members, &head);
            match result {
                Err(false) => self.stats.disconnected += 1,
                Err(true) => self.stats.ambiguous += 1,
                Ok(path) if path.iter().any(|&de| !usable(de)) => self.stats.disconnected += 1,
                Ok(path) => {
                    self.stats.used += 1;
                    if *only {
                        for i in 1..path.len() {
                            for other in outgoing(path[i - 1]).into_iter().filter(|&de| de != path[i]) {
                                let mut ban = path[..i].to_vec();
                                ban.push(other);
                                bans.push(ban);
                            }
                        }
                    } else {
                        bans.push(path);
                    }
                }
            }
        }
        expand(&bans, edge_way.len() * 2, head, outgoing)
    }
}

/// A unique joining node between each pair, one arrival/departure on the
/// from/to ways, and one simple path through each via way. Never guess a side.
fn sequence(ways: &[u32], members: &BTreeMap<u32, Vec<u32>>, head: &impl Fn(u32) -> u32) -> Result<Vec<u32>, bool> {
    let mut joins = Vec::new();
    for pair in ways.windows(2) {
        let a: BTreeSet<_> = members[&pair[0]].iter().map(|&de| head(de)).collect();
        let b: BTreeSet<_> = members[&pair[1]].iter().map(|&de| head(de)).collect();
        let common: Vec<_> = a.intersection(&b).copied().collect();
        if common.is_empty() {
            return Err(false);
        }
        if common.len() != 1 {
            return Err(true);
        }
        joins.push(common[0]);
    }
    let arrival: Vec<_> = members[&ways[0]].iter().copied().filter(|&de| head(de) == joins[0]).collect();
    let departure: Vec<_> = members[ways.last().unwrap()]
        .iter()
        .copied()
        .filter(|&de| head(de ^ 1) == *joins.last().unwrap())
        .collect();
    if arrival.len() != 1 || departure.len() != 1 {
        return Err(true);
    }
    let mut path = vec![arrival[0]];
    for (i, &way) in ways[1..ways.len() - 1].iter().enumerate() {
        let mut node = joins[i];
        let end = joins[i + 1];
        if node == end {
            return Err(true);
        }
        let mut previous = None;
        let mut seen = BTreeSet::new();
        while node != end {
            if !seen.insert(node) {
                return Err(true);
            }
            let next: Vec<_> = members[&way]
                .iter()
                .copied()
                .filter(|&de| head(de ^ 1) == node && Some(de ^ 1) != previous)
                .collect();
            if next.is_empty() {
                return Err(false);
            }
            if next.len() != 1 {
                return Err(true);
            }
            let de = next[0];
            path.push(de);
            node = head(de);
            previous = Some(de);
        }
    }
    path.push(departure[0]);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_via_way_can_span_several_graph_stretches() {
        let ends = [[0, 1], [1, 2], [2, 3], [3, 4]];
        let head = |de: u32| ends[(de >> 1) as usize][usize::from(de & 1 == 0)];
        let members = BTreeMap::from([(10, vec![0, 1]), (20, vec![2, 3, 4, 5]), (30, vec![6, 7])]);
        assert_eq!(sequence(&[10, 20, 30], &members, &head).unwrap(), [0, 2, 4, 6]);
        assert_eq!(sequence(&[30, 20, 10], &members, &head).unwrap(), [7, 5, 3, 1]);
    }
}
