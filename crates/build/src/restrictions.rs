//! Simple bike restrictions, resolved while the build still has junctions
//! and stretches in memory. Only the ways named by restrictions are indexed.

use crate::osm::{Restriction, Ways};
use anyhow::Result;
use sidewinder_core::graph::NONE;
use sidewinder_core::kinds::N_TURN_BAN;

#[derive(Default, Debug)]
pub struct RestrictionStats {
    pub via: crate::via_ways::Stats,
    pub used: usize,
    pub except_bicycle: usize,
    pub unknown_kind: usize,
    pub no_junction: usize,
    pub missing_way: usize,
    /// Car roads: naming a way no bike may use (such as a ramp).
    pub not_bike: usize,
    pub conditional: usize,
    pub malformed: usize,
    pub not_at_via: usize,
    /// A way that runs on through the via junction: which turn is meant
    /// depends on the side, so it's left alone rather than guessed.
    pub not_split: usize,
}

impl RestrictionStats {
    pub fn skipped(&self) -> usize {
        self.conditional
            + self.malformed
            + self.except_bicycle
            + self.unknown_kind
            + self.no_junction
            + self.missing_way
            + self.not_bike
            + self.not_at_via
            + self.not_split
    }
}

struct Pending {
    only: bool,
    from: u32,
    to: u32,
    via: u32,
    flags: u16,
}

pub(crate) fn is_exempt(except: &str, car: bool) -> bool {
    except.split(';').any(|s| {
        if car {
            matches!(s.trim(), "motorcar" | "motor_vehicle" | "vehicle")
        } else {
            s.trim() == "bicycle"
        }
    })
}

pub struct Restrictions {
    pending: Vec<Pending>,
    car: bool,
    pub stats: RestrictionStats,
}

impl Restrictions {
    /// `junction` gives a node's place in the build and its flags, only if
    /// it will be a junction. Ways are read in batches, never held whole.
    pub fn prepare(restrictions: Vec<Restriction>, ways: &Ways, junction: impl Fn(i64) -> Option<(u32, u16)>) -> Result<Self> {
        Self::prepare_mode(restrictions, ways, junction, &[], false)
    }

    pub fn prepare_car(
        restrictions: Vec<Restriction>,
        ways: &Ways,
        junction: impl Fn(i64) -> Option<(u32, u16)>,
        cars: &[sidewinder_core::car::CarWay],
    ) -> Result<Self> {
        Self::prepare_mode(restrictions, ways, junction, cars, true)
    }

    fn prepare_mode(
        restrictions: Vec<Restriction>,
        ways: &Ways,
        junction: impl Fn(i64) -> Option<(u32, u16)>,
        cars: &[sidewinder_core::car::CarWay],
        car: bool,
    ) -> Result<Self> {
        let mut stats = RestrictionStats::default();
        let mut kept = Vec::new();
        for mut r in restrictions {
            if car {
                r.kind = r.car_kind.clone();
            }
            if car && r.car_conditional {
                stats.conditional += 1;
                continue;
            }
            if car && r.ambiguous_members {
                stats.malformed += 1;
                continue;
            }
            if is_exempt(&r.except, car) {
                stats.except_bicycle += 1;
            } else if if car {
                !crate::via_ways::supported(&r.kind)
            } else {
                !r.kind.starts_with("no_") && !r.kind.starts_with("only_")
            } {
                stats.unknown_kind += 1;
            } else if let Some((via, flags)) = junction(r.via) {
                kept.push((r, via, flags));
            } else {
                stats.no_junction += 1;
            }
        }
        let mut ids: Vec<i64> = kept.iter().flat_map(|(r, _, _)| [r.from, r.to]).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut indices = vec![NONE; ids.len()];
        // Ways no bike may use and scofflaw profiles cannot open (including closed trunks).
        let mut closed = vec![false; ids.len()];
        if !ids.is_empty() {
            let mut at = 0;
            ways.each(|first, ways| {
                for (i, w) in ways.iter().enumerate() {
                    while at < ids.len() && ids[at] < w.osm_id {
                        at += 1;
                    }
                    if at == ids.len() {
                        break;
                    }
                    if ids[at] == w.osm_id {
                        indices[at] = (first + i) as u32;
                        closed[at] = if car {
                            cars[first + i].fwd == 0 && cars[first + i].bwd == 0
                        } else {
                            !w.has(sidewinder_core::graph::W_BIKE) && !sidewinder_core::cost::alleycat_opens_way(w)
                        };
                        at += 1;
                    }
                }
                Ok(())
            })?;
        }
        let index = |id| indices[ids.binary_search(&id).expect("kept restriction way id must exist in ids")];
        let is_closed = |id| closed[ids.binary_search(&id).expect("kept restriction way id must exist in ids")];
        let mut pending = Vec::with_capacity(kept.len());
        for (r, via, flags) in kept {
            let (from, to) = (index(r.from), index(r.to));
            if from == NONE || to == NONE {
                stats.missing_way += 1;
            } else if is_closed(r.from) || is_closed(r.to) {
                stats.not_bike += 1;
            } else {
                pending.push(Pending {
                    only: r.kind.starts_with("only_"),
                    from,
                    to,
                    via,
                    flags,
                });
            }
        }
        Ok(Self { pending, stats, car })
    }

    /// Junctions have now been given their final numbers in the graph.
    pub fn renumber(&mut self, tid: &[u32]) {
        for r in &mut self.pending {
            r.via = tid[r.via as usize];
        }
    }

    /// Banned pairs and the flags to write at their junctions. The from-way
    /// and the to-way must each end at the via junction, whichever way they
    /// were drawn.
    pub fn resolve(&mut self, edge_way: &[u32], first_out: &[u32], arc_de: &[u32]) -> (Vec<[u32; 2]>, Vec<(u32, u16)>) {
        self.resolve_with(edge_way, first_out, arc_de, |_| true)
    }

    pub fn resolve_with(&mut self, edge_way: &[u32], first_out: &[u32], arc_de: &[u32], usable: impl Fn(u32) -> bool) -> (Vec<[u32; 2]>, Vec<(u32, u16)>) {
        let mut bans = Vec::new();
        let mut flags = Vec::new();
        for r in self.pending.drain(..) {
            let arcs = &arc_de[first_out[r.via as usize] as usize..first_out[r.via as usize + 1] as usize];
            let way = |de: u32| edge_way[(de >> 1) as usize];
            let (n_from, n_to) = (
                arcs.iter().filter(|&&a| way(a) == r.from).count(),
                arcs.iter().filter(|&&a| way(a) == r.to).count(),
            );
            if n_from == 0 || n_to == 0 {
                self.stats.not_at_via += 1;
                continue;
            }
            if n_from > 1 || n_to > 1 {
                self.stats.not_split += 1;
                continue;
            }
            let before = bans.len();
            for &a in arcs.iter().filter(|&&a| way(a) == r.from) {
                for &b in arcs {
                    // Even an only-turn onto the same way rules out turning back.
                    if usable(a ^ 1) && usable(b) && if r.only { way(b) != r.to || a == b } else { way(b) == r.to } {
                        bans.push([a ^ 1, b]);
                    }
                }
            }
            self.stats.used += 1;
            if bans.len() > before {
                flags.push((r.via, r.flags | if self.car { sidewinder_core::kinds::N_CAR_BAN } else { N_TURN_BAN }));
            }
        }
        bans.sort_unstable();
        bans.dedup();
        flags.sort_unstable();
        flags.dedup();
        (bans, flags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sidewinder_core::graph::WayInfo;
    use sidewinder_core::kinds::N_SIGNALS;

    fn restriction(kind: &str) -> Restriction {
        Restriction {
            kind: kind.into(),
            car_kind: kind.into(),
            car_conditional: false,
            from: 10,
            via: 100,
            via_ways: Vec::new(),
            ambiguous_members: false,
            conditional: false,
            to: 20,
            except: String::new(),
        }
    }

    fn prepare(rs: Vec<Restriction>) -> Restrictions {
        let ways = Ways::for_test(&[10, 20, 30].map(|osm_id| WayInfo {
            osm_id,
            flags: sidewinder_core::graph::W_BIKE,
            ..Default::default()
        }));
        Restrictions::prepare(rs, &ways, |id| (id == 100).then_some((0, N_SIGNALS))).unwrap()
    }

    #[test]
    fn cars_use_their_kind_exceptions_and_conditions_separately() {
        let ways = Ways::for_test(&[10, 20, 30].map(|osm_id| WayInfo { osm_id, ..Default::default() }));
        let cars = vec![
            sidewinder_core::car::CarWay {
                fwd: 30,
                bwd: 30,
                ..Default::default()
            };
            3
        ];
        let mut kept = restriction("no_left_turn");
        kept.kind = "only_right_turn".into();
        kept.except = "bicycle".into();
        let mut conditional = kept.clone();
        conditional.car_conditional = true;
        let mut exempt = kept.clone();
        exempt.except = "bus; motor_vehicle".into();
        let mut r = Restrictions::prepare_car(vec![kept, conditional, exempt], &ways, |_| Some((0, 0)), &cars).unwrap();
        let (bans, flags) = r.resolve(WAYS, &[0, 4], ARCS);
        assert_eq!(bans, [[1, 3]]);
        assert_eq!(flags, [(0, sidewinder_core::kinds::N_CAR_BAN)]);
        assert_eq!((r.stats.used, r.stats.conditional, r.stats.except_bicycle), (1, 1, 1));
    }

    // Four stretches meet at the junction: way 10's, drawn away from it
    // (direction 1 arrives), way 20's, drawn towards it (direction 2 leaves),
    // and two of way 30, which runs on through.
    const WAYS: &[u32] = &[0, 1, 2, 2];
    const ARCS: &[u32] = &[0, 3, 4, 7];

    #[test]
    fn no_turn() {
        let mut r = prepare(vec![restriction("no_left_turn"), restriction("no_left_turn")]);
        let (bans, flags) = r.resolve(WAYS, &[0, 4], ARCS);
        assert_eq!(bans, [[1, 3]]);
        assert_eq!(flags, [(0, N_SIGNALS | N_TURN_BAN)]);
        assert_eq!((r.stats.used, r.stats.skipped()), (2, 0));
    }

    #[test]
    fn only_turn_bans_other_departures_and_turning_back() {
        let mut r = prepare(vec![restriction("only_right_turn")]);
        // Renumbering follows the build's junction order.
        r.renumber(&[1]);
        let (bans, flags) = r.resolve(WAYS, &[0, 0, 4], ARCS);
        assert_eq!(bans, [[1, 0], [1, 4], [1, 7]]);
        assert_eq!(flags, [(1, N_SIGNALS | N_TURN_BAN)]);
        assert_eq!(r.stats.used, 1);
    }

    #[test]
    fn a_way_running_on_through_the_junction_is_left_alone() {
        let mut from = restriction("no_left_turn");
        from.from = 30;
        let mut to = restriction("no_left_turn");
        to.to = 30;
        let mut r = prepare(vec![from, to]);
        assert!(r.resolve(WAYS, &[0, 4], ARCS).0.is_empty());
        assert_eq!((r.stats.used, r.stats.not_split), (0, 2));
    }

    #[test]
    fn bicycles_in_the_exception_list_are_exempt() {
        let mut exempt = restriction("no_left_turn");
        exempt.except = "bus; bicycle ;taxi".into();
        let mut kept = restriction("no_left_turn");
        kept.except = "bus;motorcycle".into();
        let mut r = prepare(vec![exempt, kept]);
        assert_eq!(r.resolve(WAYS, &[0, 4], ARCS).0.len(), 1);
        assert_eq!((r.stats.used, r.stats.except_bicycle), (1, 1));
    }

    #[test]
    fn skips_nodes_that_are_not_junctions_and_missing_ways() {
        let mut node = restriction("no_left_turn");
        node.via = 101;
        let mut way = restriction("no_left_turn");
        way.to = 99;
        let mut disconnected = restriction("no_left_turn");
        disconnected.to = 30;
        let mut r = prepare(vec![node, way, disconnected, restriction("give_way")]);
        assert!(r.resolve(&[0, 1], &[0, 2], &[1, 2]).0.is_empty());
        assert_eq!(
            (r.stats.no_junction, r.stats.missing_way, r.stats.not_at_via, r.stats.unknown_kind),
            (1, 1, 1, 1)
        );
        assert_eq!((r.stats.used, r.stats.skipped()), (0, 4));
    }
}
