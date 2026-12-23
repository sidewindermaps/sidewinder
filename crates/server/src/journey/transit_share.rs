//! Share bikes on the way to and from the rides (`POST /v1/journey` with
//! transit and share): the docks a rider walks to, rides from and walks on
//! from, merged into the transit planner's access and egress.

use super::ways::{Ends, TransitEndsCtx, TransitEndsWalk, TransitSharePath, TransitWayAsk};
use super::*;

fn retain_faster(paths: &mut HashMap<u32, TransitSharePath>, walking: &[(u32, u32)]) {
    for &(stop, seconds) in walking {
        if paths.get(&stop).is_some_and(|p| seconds <= p.seconds.round() as u32) {
            paths.remove(&stop);
        }
    }
}

struct ReachedDock {
    di: usize,
    other: usize,
    elapsed: f64,
    score: f64,
    /// `(tier, station_key, estimated_chain_seconds)` for the closest reachable
    /// rail or ferry stop (`tier = 0` for heavy rail / ferry, `1` for metro / tram / cable).
    rail: Option<(u8, u32, f64)>,
    cell: (i64, i64),
}

fn dock_cell(at: [f64; 2]) -> (i64, i64) {
    // ~300 m grid cells, scaled by cos(lat) so cell width stays roughly uniform at all latitudes.
    let cos = at[1].to_radians().cos().max(0.2);
    ((at[0] * cos / 0.0027).floor() as i64, (at[1] / 0.0027).floor() as i64)
}

fn stop_modes(tr: &crate::transit::Transit, stop: u32, public: bool, take_train: bool, take_bus: bool) -> (bool, Option<u8>) {
    if tr.tt.routes.is_empty() {
        return (true, None);
    }
    let mut allowed = false;
    let mut rail_tier: Option<u8> = None;
    for &[r, _] in tr.tt.stop_routes(stop) {
        if public && !tr.public_routes[r as usize] {
            continue;
        }
        let mode = tr.tt.line_of(r).mode;
        match sidewinder_transit::bikes::take_kind(mode) {
            0 if take_train => {
                allowed = true;
                let tier = u8::from(mode != sidewinder_transit::bikes::RAIL);
                rail_tier = Some(rail_tier.map_or(tier, |old| old.min(tier)));
            }
            1 if take_bus => {
                allowed = true;
            }
            2 | 3 => {
                allowed = true;
                let tier = u8::from(mode != sidewinder_transit::bikes::FERRY);
                rail_tier = Some(rail_tier.map_or(tier, |old| old.min(tier)));
            }
            _ => {}
        }
    }
    (allowed, rail_tier)
}

/// Choose up to `limit` reached docks without letting dense clusters near the
/// endpoint crowd out rail hubs further along the 20-minute bike radius:
/// 1. Keep the fastest dock per distinct rail/ferry station (heavy rail and
///    ferries before urban metro/tram, up to half the budget when buses are
///    also requested, or all of it for train-only).
/// 2. Spread remaining slots across ~300 m spatial cells (up to 2 docks per
///    cell, so a rail champion does not lock out a nearby bus dock) by chain time.
/// 3. Fill any leftover slots by chain time.
fn select_docks(reached: Vec<ReachedDock>, limit: usize, take_bus: bool) -> Vec<(usize, usize, f64)> {
    if limit == 0 || reached.is_empty() {
        return Vec::new();
    }
    if reached.len() <= limit {
        let mut order: Vec<usize> = (0..reached.len()).collect();
        order.sort_by(|&a, &b| reached[a].score.total_cmp(&reached[b].score).then(reached[a].di.cmp(&reached[b].di)));
        return order.into_iter().map(|i| (reached[i].di, reached[i].other, reached[i].elapsed)).collect();
    }
    let mut picked = vec![false; reached.len()];
    let mut selected = Vec::with_capacity(limit);
    let mut cell_counts: HashMap<(i64, i64), usize> = HashMap::new();

    // Pass 1: best dock per distinct rail/ferry station (heavy rail / ferry first).
    let mut best_by_station: HashMap<u32, (u8, usize, f64)> = HashMap::new();
    for (idx, r) in reached.iter().enumerate() {
        if let Some((tier, station, rail_score)) = r.rail {
            match best_by_station.get_mut(&station) {
                Some((old_tier, old_idx, old_score))
                    if tier < *old_tier || (tier == *old_tier && (rail_score < *old_score || (rail_score == *old_score && r.di < reached[*old_idx].di))) =>
                {
                    *old_tier = tier;
                    *old_idx = idx;
                    *old_score = rail_score;
                }
                None => {
                    best_by_station.insert(station, (tier, idx, rail_score));
                }
                _ => {}
            }
        }
    }
    let mut rail_picks: Vec<(u8, usize, f64)> = best_by_station.into_values().collect();
    rail_picks.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.total_cmp(&b.2)).then(reached[a.1].di.cmp(&reached[b.1].di)));
    let rail_cap = if take_bus { (limit / 2).max(1) } else { limit };
    for (_, idx, _) in rail_picks.into_iter().take(rail_cap) {
        if !picked[idx] {
            picked[idx] = true;
            *cell_counts.entry(reached[idx].cell).or_insert(0) += 1;
            selected.push((reached[idx].di, reached[idx].other, reached[idx].elapsed));
        }
    }

    // Pass 2: spatially spread remaining docks by estimated chain time (up to 2 per cell).
    let mut by_score: Vec<usize> = (0..reached.len()).filter(|&i| !picked[i]).collect();
    by_score.sort_by(|&a, &b| reached[a].score.total_cmp(&reached[b].score).then(reached[a].di.cmp(&reached[b].di)));
    for &idx in &by_score {
        if selected.len() >= limit {
            break;
        }
        let count = cell_counts.entry(reached[idx].cell).or_insert(0);
        if *count < 2 {
            *count += 1;
            picked[idx] = true;
            selected.push((reached[idx].di, reached[idx].other, reached[idx].elapsed));
        }
    }

    // Pass 3: fill any remaining slots by chain time.
    for idx in by_score {
        if selected.len() >= limit {
            break;
        }
        if !picked[idx] {
            picked[idx] = true;
            selected.push((reached[idx].di, reached[idx].other, reached[idx].elapsed));
        }
    }
    selected
}

pub(crate) fn merge_attribution(credits: &mut Vec<Value>, extra: &[Value]) {
    for c in extra {
        if !credits.iter().any(|old| old["source"] == c["source"]) {
            credits.push(c.clone());
        }
    }
}

pub(crate) struct TransitShareEnds {
    pub(crate) settled: usize,
    there: HashMap<u32, TransitSharePath>,
    back: HashMap<u32, TransitSharePath>,
    credits: Vec<Value>,
    systems: Vec<String>,
    pickups: usize,
    dropoffs: usize,
    has_elevation: bool,
}
impl TransitShareEnds {
    pub(crate) fn merge(&self, ends: &mut Ends, forward: bool, buffer: f64) {
        for (&stop, path) in if forward { &self.there } else { &self.back } {
            let seconds = (path.seconds + buffer).round() as u32;
            if let Some(old) = ends.stops.iter_mut().find(|s| s.0 == stop) {
                if old.1 <= seconds {
                    continue;
                }
                old.1 = seconds;
            } else {
                ends.stops.push((stop, seconds));
            }
            ends.links.insert(stop, path.link);
            ends.shares.insert(stop, path.clone());
        }
    }
    pub(crate) fn finish(&self, options: &[Value], credits: &mut Vec<Value>, engine: &mut Value, ms: f64) {
        let used: HashSet<_> = options
            .iter()
            .flat_map(|o| o["legs"].as_array().into_iter().flatten())
            .filter_map(|l| l["vehicle"]["system"].as_str())
            .collect();
        for c in &self.credits {
            if used.contains(c["source"].as_str().unwrap().strip_prefix("share:").unwrap()) {
                merge_attribution(credits, std::slice::from_ref(c));
            }
        }
        if !options.is_empty() {
            let base = if self.has_elevation {
                &*sidewinder_core::credit::ELEVATION
            } else {
                &*sidewinder_core::credit::MAP
            };
            if let Some(extra) = base.as_array() {
                merge_attribution(credits, extra);
            }
        }
        engine["share"] = json!({"systems":self.systems,"pickups":self.pickups,"dropoffs":self.dropoffs,"treesMs":ms,"legsMs":engine["transit"]["legsMs"]});
    }
}

impl App {
    pub(crate) fn transit_share_ends<const PUBLIC: bool>(
        &self,
        map: &crate::Map,
        tr: &crate::transit::Transit,
        body: &Body,
        control: &SearchControl,
    ) -> Result<TransitShareEnds, Problem> {
        use sidewinder_transit::link;
        if body.docks.empty.len() > 500 || body.docks.full.len() > 500 {
            return Err(Problem::bad("Docks empty and full each allow at most 500 ids."));
        }
        let planned = body.share_bike.as_deref().unwrap_or("classic");
        if !matches!(planned, "classic" | "electric") {
            return Err(Problem::bad("ShareBike is classic or electric."));
        }
        if body.bike_speed.is_some_and(|s| !s.is_finite() || s <= 0.0) {
            return Err(Problem::bad("BikeSpeed must be positive metres per second."));
        }
        let (take_train, take_bus) = match body.take.as_deref() {
            Some(t) if !t.is_empty() => (t.iter().any(|x| x == "train"), t.iter().any(|x| x == "bus")),
            _ => (true, true),
        };
        let walk_pace = crate::transit::pace(false, body.speed);
        let avoid: crate::avoid::Avoid = if body.avoid.is_null() {
            Default::default()
        } else {
            serde_json::from_value(body.avoid.clone()).map_err(|e| Problem::bad(e.to_string()))?
        };
        let mut foot = body.walk().params.clone();
        if let Some(sides) = body.sides {
            foot.sides = sides;
        }
        let fm = avoid.resolve_for_route_controlled(map, &foot, control)?.metric;
        let bm = avoid.resolve_for_route_controlled(map, &body.bike().params, control)?.metric;
        let snapshot = self
            .share
            .as_ref()
            .and_then(|s| s.snapshot(self.maps.iter().position(|m| std::ptr::eq(m, map)).unwrap()))
            .ok_or_else(no_share)?;
        let systems: Vec<_> = snapshot
            .file
            .systems
            .iter()
            .filter(|s| (!PUBLIC || s.clients == Clients::Public) && s.offers.iter().any(|o| o == planned))
            .collect();
        if systems.is_empty() {
            return Err(no_share());
        }
        let empty: HashSet<_> = body.docks.empty.iter().collect();
        let full: HashSet<_> = body.docks.full.iter().collect();
        let of = map.opened(&fm);
        let ob = map.opened(&bm);
        let mut placed = HashMap::new();
        let mut result = TransitShareEnds {
            settled: 0,
            there: HashMap::new(),
            back: HashMap::new(),
            credits: Vec::new(),
            systems: Vec::new(),
            pickups: 0,
            dropoffs: 0,
            has_elevation: crate::map_has_elevation(map),
        };
        for forward in [true, false] {
            let at = point(if forward { &body.from } else { &body.to })?;
            let src = map.snap_point(&fm, at)?;
            let mut walk = Tree::new(map.g);
            walk.control = control.shared(LEG_WORK);
            let bound = (600.0 * walk_pace / (5.0 / 3.6)) as f32;
            if forward {
                walk.forward_within(map.g, &fm, &src, bound, crate::isochrone::WIDEN_UNTIL);
            } else {
                walk.backward_within(map.g, &fm, &src, bound, crate::isochrone::WIDEN_UNTIL);
            }
            walk.result().map_err(stopped)?;
            result.settled += walk.settled;
            let mut candidates = Vec::new();
            for (si, s) in systems.iter().enumerate() {
                let mut seeds = Vec::new();
                for (di, d) in s.docks.iter().enumerate() {
                    if (if forward { &empty } else { &full }).contains(&d.id) {
                        continue;
                    }
                    if !near_walk(d.at, src.point, 600.0, walk_pace) {
                        continue;
                    }
                    let Some(f) = map.snapper.snap(map.g, of.as_ref().unwrap_or(&fm), d.at, 100.0) else {
                        continue;
                    };
                    let got = if forward {
                        walk.to_point(map.g, &fm, &f)
                    } else {
                        walk.from_point(map.g, &fm, &f)
                    };
                    if let Some((_, _, secs)) = got {
                        let secs = f64::from(secs) * (5.0 / 3.6) / walk_pace;
                        if secs <= 600.0 {
                            let b = placed
                                .entry((si, di))
                                .or_insert_with(|| map.snapper.snap(map.g, ob.as_ref().unwrap_or(&bm), d.at, 100.0));
                            if b.is_some() {
                                seeds.push((di, secs));
                            }
                        }
                    }
                }
                seeds.sort_by(|a, b| a.1.total_cmp(&b.1));
                seeds.truncate(64);
                if !seeds.is_empty() {
                    candidates.push((si, seeds));
                }
            }
            candidates.sort_by(|a, b| a.1[0].1.total_cmp(&b.1[0].1));
            candidates.truncate(2);
            // Split the per-end budget fairly between the (at most two) systems.
            let dock_limit = 64 / candidates.len().max(1);
            for (si, initial) in candidates {
                let s = systems[si];
                let bike_pace = s.bike_pace(planned, body.bike_speed);
                let scale = bike_pace / 5.0;
                if !result.systems.contains(&s.id) {
                    result.systems.push(s.id.clone());
                    result.credits.push(s.credit());
                }
                if forward {
                    result.pickups += initial.len();
                } else {
                    result.dropoffs += initial.len();
                }
                let overhead = f64::from(s.unlock + s.dock_time);
                let seeds: Vec<_> = initial
                    .iter()
                    .map(|&(di, secs)| Seed {
                        snap: placed[&(si, di)].unwrap(),
                        cost: ((secs + overhead) * scale) as f32,
                        seconds: ((secs + overhead) * scale) as f32,
                        label: di as u32,
                    })
                    .collect();
                let mut ride = SeedTree::new(map.g);
                ride.control = control.shared(LEG_WORK);
                let bound = ((600.0 + overhead + 1200.0) * scale) as f32;
                if forward {
                    ride.forward_seeds(map.g, &bm, &seeds, bound, crate::isochrone::WIDEN_UNTIL, None);
                } else {
                    ride.backward_seeds(map.g, &bm, &seeds, bound, crate::isochrone::WIDEN_UNTIL);
                }
                result.settled += ride.settled;
                if let Err(reason) = ride.result() {
                    control.request_result().map_err(stopped)?;
                    if reason != SearchStopped::Exhausted {
                        return Err(stopped(reason));
                    }
                    // Reverse trees do not expose a finality frontier. Walking
                    // remains available if this bounded share search cannot finish.
                    if !forward {
                        continue;
                    }
                }
                let mut reached = Vec::new();
                for (di, d) in s.docks.iter().enumerate() {
                    if (if forward { &full } else { &empty }).contains(&d.id) {
                        continue;
                    }
                    // A ride can extend beyond the endpoint's walking radius.
                    // Use a conservative 30 km/h nominal bike bound (including ferries).
                    if haversine(src.point, d.at) > 600.0 * walk_pace * 3.0 + 1200.0 * bike_pace * (30.0 / 18.0) + 200.0 {
                        continue;
                    }
                    let Some(b) = *placed
                        .entry((si, di))
                        .or_insert_with(|| map.snapper.snap(map.g, ob.as_ref().unwrap_or(&bm), d.at, 100.0))
                    else {
                        continue;
                    };
                    if ride.result().is_err() && !ride.point_is_final(map.g, &bm, &b) {
                        continue;
                    }
                    let got = if forward {
                        ride.to_point_labelled(map.g, &bm, &b)
                    } else {
                        ride.from_point_labelled(map.g, &bm, &b)
                    };
                    let Some(((_, _, secs), label)) = got else {
                        continue;
                    };
                    let other = label as usize;
                    let elapsed = f64::from(secs) / scale;
                    let start = initial.iter().find(|x| x.0 == other).unwrap().1;
                    if other == di || elapsed - start - overhead > 1200.0 {
                        continue;
                    }
                    // Estimate the final walk before spending one of the bounded
                    // street trees. Only linked stops serving a requested mode
                    // can supply a usable chain; selected docks still need an
                    // actual five-minute routed walk.
                    let mut best_any: Option<f64> = None;
                    let mut best_rail: Option<(u8, u32, f64)> = None;
                    let rail_walk_m = 300.0 * walk_pace * 1.2;
                    for (stop, metres) in tr.near(d.at, 300.0 * walk_pace * 3.0 + 200.0) {
                        if tr.tt.stop_links(stop, false).next().is_none() {
                            continue;
                        }
                        let (allowed, rail_tier) = stop_modes(tr, stop, PUBLIC, take_train, take_bus);
                        if !allowed {
                            continue;
                        }
                        let walk_s = metres / walk_pace;
                        if best_any.is_none_or(|old| walk_s < old) {
                            best_any = Some(walk_s);
                        }
                        // Only claim a rail champion slot when the station is within
                        // crow-fly five-minute walking range; farther stops cannot
                        // pass the 300-second routed walk in transit_ends.
                        if let Some(tier) = rail_tier
                            && metres <= rail_walk_m
                            && best_rail.is_none_or(|(old_tier, _, old_w)| tier < old_tier || (tier == old_tier && walk_s < old_w))
                        {
                            let st = tr.tt.stops[stop as usize].station;
                            let station_key = if st != sidewinder_transit::tt::NONE { st } else { stop | 0x8000_0000 };
                            best_rail = Some((tier, station_key, walk_s));
                        }
                    }
                    if let Some(stop_walk) = best_any {
                        reached.push(ReachedDock {
                            di,
                            other,
                            elapsed,
                            score: elapsed + stop_walk,
                            rail: best_rail.map(|(tier, st, w)| (tier, st, elapsed + w)),
                            cell: dock_cell(d.at),
                        });
                    }
                }
                let dock_walk = TransitEndsWalk {
                    forward,
                    limit: 300.0,
                    pace: walk_pace,
                    nominal: 5.0 / 3.6,
                    buffer: 0.0,
                };
                for (di, other, elapsed) in select_docks(reached, dock_limit, take_bus) {
                    let d = &s.docks[di];
                    let dock_ctrl = control.shared(LEG_WORK);
                    let dock_ctx = TransitEndsCtx {
                        map,
                        tr,
                        m: &fm,
                        control: &dock_ctrl,
                    };
                    let ends = self.transit_ends(&dock_ctx, d.at, dock_walk)?;
                    result.settled += ends.settled;
                    let paths = if forward { &mut result.there } else { &mut result.back };
                    for (stop, seconds) in ends.stops {
                        let Some(&l) = ends.links.get(&stop) else {
                            continue;
                        };
                        let total = elapsed + f64::from(seconds);
                        if paths.get(&stop).is_some_and(|old| old.seconds <= total) {
                            continue;
                        }
                        let (f, t) = if forward { (&s.docks[other], d) } else { (d, &s.docks[other]) };
                        let street = link::snap_of(map.g, &l).point;
                        paths.insert(stop, TransitSharePath {
                            points: if forward { [at, f.at, t.at, street] } else { [street, f.at, t.at, at] },
                            names: [if forward { "Start".into() } else { tr.tt.str(tr.tt.stops[stop as usize].name).into() }, f.name.clone(), t.name.clone(), if forward { tr.tt.str(tr.tt.stops[stop as usize].name).into() } else { "Finish".into() }],
                            ride: json!({"vehicle":{"shared":true,"system":s.id,"name":s.name,"type":"bike","planned":planned,"offers":s.offers},"from":{"dock":dock(s,f)},"to":{"dock":dock(s,t)},"unlock":s.unlock,"dockTime":s.dock_time,"alternatives":{"from":[],"to":[]}}),
                            seconds: total, link: l, forward, bike_pace,
                        });
                    }
                }
            }
        }
        // The ordinary transit pass can stop at 20 minutes. Compare against
        // walking out to the longest surviving chain, independently of that pass.
        for forward in [true, false] {
            let paths = if forward { &mut result.there } else { &mut result.back };
            let longest = paths.values().map(|p| p.seconds).fold(0.0, f64::max);
            if longest > 0.0 {
                let at = point(if forward { &body.from } else { &body.to })?;
                let walk_ctx = TransitEndsCtx { map, tr, m: &fm, control };
                let walk = TransitEndsWalk {
                    forward,
                    limit: longest.ceil(),
                    pace: walk_pace,
                    nominal: 5.0 / 3.6,
                    buffer: 0.0,
                };
                let walking = self.transit_ends(&walk_ctx, at, walk)?;
                result.settled += walking.settled;
                retain_faster(paths, &walking.stops);
            }
        }
        if result.systems.is_empty() {
            return Err(no_share());
        }
        Ok(result)
    }

    pub(crate) fn transit_share_way(&self, body: &crate::transit::TransitBody, path: &TransitSharePath, control: &SearchControl) -> Option<Way> {
        let prefs = StreetPreferences {
            sides: body.sides,
            avoid: &body.avoid,
        };
        let bike_prefs = StreetPreferences { sides: None, ..prefs };
        let walk_street = body.street();
        let bike_street = body.bike.as_ref().unwrap_or(walk_street);
        let mut legs = Vec::new();
        let mut seconds = 0.0;
        for i in 0..3 {
            let bike = i == 1;
            let ask = TransitWayAsk {
                prefs: if bike { &bike_prefs } else { &prefs },
                street: if bike { bike_street } else { walk_street },
                kind: if bike { "bike" } else { "walk" },
                pace: if bike { path.bike_pace } else { crate::transit::pace(false, body.speed) },
                nominal: if bike { 5.0 } else { 5.0 / 3.6 },
                control,
            };
            let mut way = self.transit_way(&ask, path.points[i], path.points[i + 1], (&path.names[i], &path.names[i + 1]))?;
            let bound = if bike {
                1200.0
            } else if (i == 2) == path.forward {
                300.0
            } else {
                600.0
            };
            if way.seconds > bound {
                return None;
            }
            if bike {
                for field in ["vehicle", "unlock", "dockTime", "alternatives"] {
                    way.leg[field] = path.ride[field].clone();
                }
                for end in ["from", "to"] {
                    way.leg[end]["dock"] = path.ride[end]["dock"].clone();
                }
                way.seconds += path.ride["unlock"].as_f64()? + path.ride["dockTime"].as_f64()?;
                way.leg["duration"] = json!(way.seconds.round());
            }
            seconds += way.seconds;
            legs.push(way.leg);
        }
        Some(Way {
            leg: json!(legs),
            seconds,
            cost: seconds,
        })
    }
}

#[cfg(test)]
mod dominance_tests {
    use super::*;

    #[test]
    fn walking_beyond_first_transit_limit_still_beats_share() {
        for forward in [true, false] {
            let path = TransitSharePath {
                points: [[0.0; 2]; 4],
                names: Default::default(),
                ride: Value::Null,
                seconds: 1477.0,
                link: Default::default(),
                forward,
                bike_pace: 4.0,
            };
            let mut paths = HashMap::from([(7, path)]);
            // The 20-minute transit pass has no entry for this stop.
            retain_faster(&mut paths, &[]);
            assert!(paths.contains_key(&7));
            retain_faster(&mut paths, &[(7, 1282)]);
            assert!(paths.is_empty());
        }
    }

    #[test]
    fn geographic_walk_bound_includes_ferries_and_snap_offset() {
        assert!(near_walk([0.0, 0.0], [0.03, 0.0], 600.0, 2.0));
        assert!(!near_walk([0.0, 0.0], [0.04, 0.0], 600.0, 2.0));
    }

    #[test]
    fn select_docks_preserves_distant_rail_hub_past_dense_bus_cluster() {
        // 80 dense bus-only docks clustered close to the destination, plus one
        // commuter rail hub (station 42) further away within the 20-minute ride.
        let mut reached: Vec<ReachedDock> = (0..80)
            .map(|i| ReachedDock {
                di: i,
                other: 0,
                elapsed: 200.0 + i as f64 * 5.0,
                score: 220.0 + i as f64 * 5.0,
                rail: None,
                cell: ((i / 10) as i64, 0),
            })
            .collect();
        reached.push(ReachedDock {
            di: 99,
            other: 0,
            elapsed: 1050.0,
            score: 1120.0,
            rail: Some((0, 42, 1120.0)),
            cell: (50, 50),
        });
        let picked = select_docks(reached, 64, true);
        assert_eq!(picked.len(), 64);
        assert!(picked.iter().any(|(di, _, _)| *di == 99), "rail hub dock must survive shortlisting");
    }

    #[test]
    fn select_docks_prioritizes_heavy_rail_hub_over_dense_metro_or_tram_stops() {
        // 40 distinct urban metro/tram stations (tier 1) closer to the destination,
        // plus one commuter heavy-rail hub (tier 0, station 999) further away.
        let mut reached: Vec<ReachedDock> = (0..40)
            .map(|i| ReachedDock {
                di: i,
                other: 0,
                elapsed: 200.0 + i as f64 * 10.0,
                score: 220.0 + i as f64 * 10.0,
                rail: Some((1, i as u32, 220.0 + i as f64 * 10.0)),
                cell: (i as i64, 0),
            })
            .collect();
        reached.push(ReachedDock {
            di: 99,
            other: 0,
            elapsed: 1050.0,
            score: 1100.0,
            rail: Some((0, 999, 1100.0)),
            cell: (80, 80),
        });
        // With limit=64 and take_bus=true, rail_cap is 32; tier-0 heavy rail must win a slot.
        let picked = select_docks(reached, 64, true);
        assert!(picked.iter().any(|(di, _, _)| *di == 99), "heavy-rail hub must precede urban tram/metro stops");
    }

    #[test]
    fn select_docks_deduplicates_multiple_docks_around_same_rail_station() {
        // 10 docks right beside station 1 should take only 1 rail-champion slot
        // so station 2 (further away) still gets its best dock.
        let mut reached = Vec::new();
        for i in 0..10 {
            reached.push(ReachedDock {
                di: i,
                other: 0,
                elapsed: 100.0 + i as f64 * 10.0,
                score: 120.0 + i as f64 * 10.0,
                rail: Some((1, 1, 120.0 + i as f64 * 10.0)),
                cell: (0, 0),
            });
        }
        reached.push(ReachedDock {
            di: 20,
            other: 0,
            elapsed: 900.0,
            score: 950.0,
            rail: Some((1, 2, 950.0)),
            cell: (10, 10),
        });
        let picked = select_docks(reached, 4, true);
        assert_eq!(picked.len(), 4);
        assert!(picked.iter().any(|(di, _, _)| *di == 0), "best dock for station 1");
        assert!(picked.iter().any(|(di, _, _)| *di == 20), "best dock for station 2");
    }
}
