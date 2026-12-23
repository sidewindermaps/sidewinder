//! `POST /v1/transit`: a trip on the rides, with the rider's own ways to and
//! from them, and with share bikes where a journey asks.

use super::*;

/// A transit trip (`POST /v1/transit`): its ends, when, and the street
/// choice for the ways to and from the rides (`mode` walk or bike).
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TransitBody {
    pub from: Vec<f64>,
    pub to: Vec<f64>,
    #[serde(default)]
    pub depart_at: Option<String>,
    #[serde(default)]
    pub arrive_by: Option<String>,
    #[serde(default)]
    pub speed: Option<f64>,
    #[serde(default)]
    pub take: Option<Vec<String>>,
    #[serde(default)]
    pub sides: Option<bool>,
    #[serde(default)]
    pub avoid: Value,
    #[serde(default)]
    pub options: Option<usize>,
    #[serde(skip)]
    pub street: Option<Resolved>,
    /// A journey's share-bike legs (transit with share): their street choice.
    #[serde(skip)]
    pub bike: Option<Resolved>,
}

crate::street_request! { TransitBody => Transit }

impl TransitBody {
    pub(super) fn street_preferences(&self) -> StreetPreferences<'_> {
        StreetPreferences {
            sides: self.sides,
            avoid: &self.avoid,
        }
    }
}

/// A client's pace rules (`_pace`): its defaults, its limits, and an older
/// app's riding pace sent for a walk.
pub fn pace(bike: bool, speed: Option<f64>) -> f64 {
    let (default, lo, hi) = if bike { (12.0 / 2.237, 2.5, 9.0) } else { (3.0 / 2.237, 0.5, 2.0) };
    match speed {
        Some(s) if s > 0.0 && s.is_finite() && !(!bike && s > 2.5) => s.clamp(lo, hi),
        _ => default,
    }
}

/// Whether the trees to and from the rides, which draw on the request's
/// own allowance, can grow at once and answer exactly as one after the
/// other: each settles at most `WIDEN_UNTIL` and holds a chunk more while
/// it runs, so with room for both, neither finds it run out either way.
fn trees_fit(control: &SearchControl) -> bool {
    control.work.remaining() >= 2 * (crate::isochrone::WIDEN_UNTIL + sidewinder_core::search::WORK_CHUNK)
}

/// Pre-merge plain street trees and `Ends` reused across the shared and plain
/// passes of `transit_with_share`. Dropping returns any checked-out trees.
#[derive(Default)]
pub(super) struct WalkEndsCache<'a> {
    trees: Option<crate::journey::ways::TransitTrees<'a>>,
    by_limit: Vec<(f64, Ends, Ends)>,
}

impl App {
    /// Draw a stored footpath on the exact links and model used at build time.
    /// Rider settings and endpoint snapping apply only to access and egress.
    pub(super) fn transit_transfer(&self, map: &Map, tt: &Timetable, from: u32, to: u32, control: &SearchControl) -> Option<Value> {
        let start = tt.foot_out_at[from as usize] as usize;
        let paths = tt.foot_out(from);
        let i = paths.iter().position(|p| p[0] == to)?;
        let kind = tt.foot_kind[start + i];
        if kind != 0 {
            let (a, b) = (tt.coord(from), tt.coord(to));
            return Some(json!({
                "kind": "walk", "within": if kind == 1 { "station" } else { "street" },
                "from": {"name": "", "coord": round_point(a), "time": Value::Null},
                "to": {"name": "", "coord": round_point(b), "time": Value::Null},
                "geometry": {"type": "LineString", "coordinates": [round_point(a), round_point(b)]},
                "distance": graph::haversine(a, b), "duration": paths[i][1],
                "steps": [], "classes": [], "infra": [], "ascent": 0,
            }));
        }
        let (a, b) = (tt.link_foot[from as usize], tt.link_foot[to as usize]);
        if !a.linked() || !b.linked() {
            return None;
        }
        let (a, b) = (link::snap_of(map.g, &a), link::snap_of(map.g, &b));
        let m = map.metric(&link::foot_params());
        let route = map.search(&m, &a, &b, &control.shared(LEG_WORK)).ok()?;
        if route.distance < 0.01 {
            let (fa, tb) = (tt.coord(from), tt.coord(to));
            return Some(json!({
                "kind": "walk",
                "from": {"name": "", "coord": round_point(fa), "time": Value::Null},
                "to": {"name": "", "coord": round_point(tb), "time": Value::Null},
                "geometry": {"type": "LineString", "coordinates": [round_point(fa), round_point(tb)]},
                "distance": graph::haversine(fa, tb), "duration": paths[i][1],
                "steps": [], "classes": [], "infra": [], "ascent": 0,
            }));
        }
        let r = crate::shape(map.g, &m, &[route], &map.crossings);
        Some(way_leg(&r, a.point, b.point, ("", ""), "walk", r["duration"].as_f64()?))
    }

    pub fn transit(&self, body: &TransitBody) -> Result<Value, Problem> {
        self.transit_controlled::<false>(body, &SearchControl::request())
    }

    pub(crate) fn transit_controlled<const PUBLIC: bool>(&self, body: &TransitBody, control: &SearchControl) -> Result<Value, Problem> {
        self.transit_with_share::<PUBLIC>(body, control, None)
    }

    pub(super) fn transit_map<const PUBLIC: bool>(&self, a: [f64; 2], b: [f64; 2]) -> Result<&Map, Problem> {
        if !self.maps.iter().any(|m| m.holds(a) && m.holds(b)) {
            return Err(off_map());
        }
        let audience = if PUBLIC {
            crate::clients::Access::Public
        } else {
            crate::clients::Access::Internal
        };
        pick_transit_pair(&self.maps, audience, a, b, false).ok_or_else(no_transit)
    }

    pub(crate) fn transit_with_share<const PUBLIC: bool>(
        &self,
        body: &TransitBody,
        control: &SearchControl,
        share: Option<&crate::journey::Body>,
    ) -> Result<Value, Problem> {
        let Some(_) = share else {
            return self.transit_with_share_impl::<PUBLIC>(body, control, None, None);
        };
        let started = Instant::now();
        let mut walk_cache = WalkEndsCache::default();
        let shared = self.transit_with_share_impl::<PUBLIC>(body, control, share, Some(&mut walk_cache));
        match &shared {
            Err(e) if e.code != "no_share" && e.code != "no_transit" => return shared,
            _ => {}
        }
        let plain = self.transit_with_share_impl::<PUBLIC>(body, control, None, Some(&mut walk_cache));
        if shared.is_err() {
            control.request_result().map_err(stopped)?;
        }
        merge_share_answers(body, shared, plain, started)
    }

    pub(super) fn transit_with_share_impl<'a, const PUBLIC: bool>(
        &'a self,
        body: &TransitBody,
        control: &SearchControl,
        share: Option<&crate::journey::Body>,
        mut walk_cache: Option<&mut WalkEndsCache<'a>>,
    ) -> Result<Value, Problem> {
        let started = Instant::now();
        let a = point(&body.from)?;
        let b = point(&body.to)?;
        let street_choice = body.street();
        let bike = street_choice.mode == "bike";
        let n_options = body.options.unwrap_or(3);
        if !(1..=5).contains(&n_options) {
            return Err(Problem::bad("Options are 1 to 5."));
        }
        let step_free = street_choice.params.step_free;
        let avoid: crate::avoid::Avoid = if body.avoid.is_null() {
            Default::default()
        } else {
            serde_json::from_value(body.avoid.clone()).map_err(|e| Problem::bad(format!("Couldn't read avoid: {e}")))?
        };
        let mut p = street_choice.params.clone();
        if body.sides == Some(true) && !p.foot {
            return Err(Problem::bad("Sides is a walking setting."));
        }
        if let Some(sides) = body.sides {
            p.sides = sides;
        }
        let take: Vec<String> = match &body.take {
            Some(t) if !t.is_empty() => {
                if let Some(bad) = t.iter().find(|x| !matches!(x.as_str(), "train" | "bus")) {
                    return Err(Problem::bad(format!("Take is train or bus, not {bad}.")));
                }
                t.clone()
            }
            _ if bike => vec!["train".into()],
            _ => vec!["train".into(), "bus".into()],
        };
        let pace = pace(bike, body.speed);
        let nominal = if bike { 18.0 / 3.6 } else { 5.0 / 3.6 };
        let buffer = if bike { BUFFER_BIKE_S } else { BUFFER_FOOT_S };
        let map = self.transit_map::<PUBLIC>(a, b)?;
        let tr = map.transit.as_ref().unwrap();
        let tt = &tr.tt;
        let arriving_by = body.arrive_by.is_some();
        let when = match body.arrive_by.as_deref().or(body.depart_at.as_deref()) {
            Some(s) => plan::parse_iso(s).ok_or_else(|| Problem::bad("Times are ISO 8601 with an offset."))?,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
        };
        let t = when - tt.t0;
        if !(0..(sidewinder_transit::tt::DAYS as i64 - 1) * 86_400).contains(&t) {
            return Err(no_transit());
        }
        let resolved = avoid.resolve_for_route_controlled(map, &p, control)?;
        let m = resolved.metric.clone();
        let share_started = Instant::now();
        let shared = share.map(|s| self.transit_share_ends::<PUBLIC>(map, tr, s, control)).transpose()?;
        let share_ms = share_started.elapsed().as_secs_f64() * 1000.0;
        let mut settled = shared.as_ref().map_or(0, |s| s.settled);
        let mut found: Vec<Journey> = Vec::new();
        let (mut access, mut egress) = (None, None);
        let mut runs = 0;
        let (mut trees_ms, mut raptor_ms) = (0.0, 0.0);
        let limits: &[f64] = if bike { &[ACCESS_S] } else { &[ACCESS_S, ACCESS_WIDE_S, ACCESS_LONG_S] };
        let max_limit = *limits.last().unwrap();
        let mut tried = 0.0;
        // The ends are snapped once, for every limit's trees.
        let (src, dst) = (map.snap_point(&m, a)?, map.snap_point(&m, b)?);
        let mut local_trees: Option<crate::journey::ways::TransitTrees<'_>> = None;
        for &limit in limits {
            // A longer walk is offered only when it gets the rider there half
            // an hour sooner (below), and a walk longer than the last limit
            // takes longer than that limit: with the best answer so far
            // arriving within the last limit and half an hour of leaving
            // (leaving that soon before the deadline, arriving by), no longer
            // walk can be offered, and the wider trees aren't needed.
            if !found.is_empty() {
                let room = if arriving_by {
                    found.iter().map(Journey::leave).max().map_or(0, |l| t - l)
                } else {
                    found.iter().map(Journey::arrive).min().map_or(0, |a| a - t)
                };
                if (room - WIDER_GAIN_S) as f64 <= tried {
                    break;
                }
            }
            tried = limit;
            let t0 = Instant::now();
            let ends_ctx = TransitEndsCtx { map, tr, m: &m, control };
            let walk_fwd = TransitEndsWalk {
                forward: true,
                limit,
                pace,
                nominal,
                buffer,
            };
            let walk_bwd = TransitEndsWalk {
                forward: false,
                buffer: 0.0,
                ..walk_fwd
            };
            let pair_ask = crate::journey::ways::TransitPairAsk {
                a,
                src: &src,
                b,
                dst: &dst,
                walk_fwd,
                walk_bwd,
                max_limit,
                parallel: trees_fit(control),
            };
            let (mut there, mut back) = if let Some(cache) = walk_cache.as_deref_mut() {
                if let Some((_, cached_there, cached_back)) = cache.by_limit.iter().find(|(l, _, _)| *l == limit) {
                    control.request_result().map_err(stopped)?;
                    (cached_there.clone(), cached_back.clone())
                } else {
                    let trees = cache.trees.get_or_insert_with(|| crate::journey::ways::TransitTrees::checkout(map));
                    let pair = self.transit_ends_pair(&ends_ctx, trees, &pair_ask)?;
                    if share.is_some() {
                        cache.by_limit.push((limit, pair.0.clone(), pair.1.clone()));
                    }
                    pair
                }
            } else {
                let trees = local_trees.get_or_insert_with(|| crate::journey::ways::TransitTrees::checkout(map));
                self.transit_ends_pair(&ends_ctx, trees, &pair_ask)?
            };
            if let Some(shared) = &shared {
                shared.merge(&mut there, true, buffer);
                shared.merge(&mut back, false, 0.0);
            }
            trees_ms += t0.elapsed().as_secs_f64() * 1000.0;
            let t0 = Instant::now();
            settled += there.settled + back.settled;
            let ask = plan::Ask {
                access: &there.stops,
                egress: &back.stops,
                take_train: take.iter().any(|x| x == "train"),
                take_bus: take.iter().any(|x| x == "bus"),
                bike,
                step_free,
                rules: &tr.rules,
                zones: &tr.zones,
                // A few spare: an option can fall out once its ways are routed.
                options: n_options + 2,
            };
            let pooled = tr.raptors.lock().unwrap_or_else(PoisonError::into_inner).pop();
            let mut r = pooled.unwrap_or_else(|| Raptor::new(tt, plan::MAX_RIDES));
            let got = if PUBLIC {
                let allowed = |route: u32| tr.public_routes[route as usize];
                if arriving_by {
                    plan::arrive_by_filtered(&mut r, tt, &ask, t, allowed)
                } else {
                    plan::leave_at_filtered(&mut r, tt, &ask, t, allowed)
                }
            } else if arriving_by {
                plan::arrive_by(&mut r, tt, &ask, t)
            } else {
                plan::leave_at(&mut r, tt, &ask, t)
            };
            tr.raptors.lock().unwrap_or_else(PoisonError::into_inner).push(r);
            runs += got.runs;
            raptor_ms += t0.elapsed().as_secs_f64() * 1000.0;
            if got.journeys.is_empty() {
                if found.is_empty() {
                    access = Some(there);
                    egress = Some(back);
                    continue;
                }
                break;
            }
            // On foot, a walk of up to 45 minutes is offered when it gets
            // the rider there half an hour sooner (leaves half an hour
            // later, arriving by): a late-night bus a long walk away rather
            // than the first train of the morning.
            let best = |js: &[Journey]| {
                if arriving_by {
                    js.iter().map(Journey::leave).max()
                } else {
                    js.iter().map(Journey::arrive).min().map(|a| -a)
                }
            };
            let better = found.is_empty() || best(&got.journeys).unwrap_or(i64::MIN) >= best(&found).unwrap_or(i64::MIN) + WIDER_GAIN_S;
            let tried_wide = limit >= ACCESS_WIDE_S;
            if better {
                found = got.journeys;
                access = Some(there);
                egress = Some(back);
            }
            if bike || tried_wide {
                break;
            }
        }
        // Return pooled trees before leg routing (unless `shared` still needs
        // them for the upcoming `plain` pass of `transit_with_share`).
        drop(local_trees);
        if share.is_none()
            && let Some(cache) = walk_cache
        {
            cache.trees = None;
        }
        control.request_result().map_err(stopped)?;
        if found.is_empty() {
            return Err(no_transit());
        }
        let (access, egress) = (access.unwrap(), egress.unwrap());
        let legs_started = Instant::now();
        // The legs: each way routed once per stop.
        let mut ways_there: HashMap<u32, Option<Way>> = HashMap::new();
        let mut ways_back: HashMap<u32, Option<Way>> = HashMap::new();
        let mut options = Vec::new();
        let kind = if bike { "bike" } else { "walk" };
        'journeys: for j in &found {
            let (Some(Leg::Access { stop: first, secs: acc }), Some(Leg::Egress { stop: last, secs: egr })) = (j.legs.first().cloned(), j.legs.last().cloned())
            else {
                continue;
            };
            let board_at = tt.coord(first);
            let alight_at = tt.coord(last);
            let link_of = |s: u32, ends: &Ends| ends.links.get(&s).copied().unwrap_or_default();
            let street = |s: u32, ends: &Ends| {
                let l = link_of(s, ends);
                if l.linked() { link::snap_of(map.g, &l).point } else { tt.coord(s) }
            };
            let prefs = body.street_preferences();
            let way_ask = TransitWayAsk {
                prefs: &prefs,
                street: street_choice,
                kind,
                pace,
                nominal,
                control,
            };
            let there = ways_there.entry(first).or_insert_with(|| {
                if let Some(path) = access.shares.get(&first) {
                    return self.transit_share_way(body, path, control);
                }
                if graph::haversine(a, board_at) < AT_STOP_M || !link_of(first, &access).linked() {
                    None
                } else {
                    self.transit_way(&way_ask, a, street(first, &access), ("Start", tr.name(first)))
                }
            });
            let there_s = match there {
                Some(w) => w.seconds + f64::from(link_of(first, &access).extra) + buffer,
                None => f64::from(acc),
            };
            if there.is_none() && acc > 0 {
                continue;
            }
            let there_leg = there.as_ref().map(|w| w.leg.clone());
            let back = ways_back.entry(last).or_insert_with(|| {
                if let Some(path) = egress.shares.get(&last) {
                    return self.transit_share_way(body, path, control);
                }
                if graph::haversine(alight_at, b) < AT_STOP_M || !link_of(last, &egress).linked() {
                    None
                } else {
                    self.transit_way(&way_ask, street(last, &egress), b, (tr.name(last), "Finish"))
                }
            });
            let back_s = match back {
                Some(w) => w.seconds + f64::from(link_of(last, &egress).extra),
                None => f64::from(egr),
            };
            if back.is_none() && egr > 0 {
                continue;
            }
            let back_leg = back.as_ref().map(|w| w.leg.clone());
            let rides: Vec<&Leg> = j.legs.iter().filter(|l| matches!(l, Leg::Ride { .. })).collect();
            let (Some(Leg::Ride { dep, .. }), Some(Leg::Ride { arr, .. })) = (rides.first(), rides.last()) else {
                continue;
            };
            let leave = dep - there_s.round() as i64;
            let arrive = arr + back_s.round() as i64;
            // The routed way can be slower than the tree said (Safer's detour
            // cap): then the option may no longer be on time.
            if !arriving_by && leave < t - 60 || arriving_by && arrive > t + 60 {
                continue;
            }
            let mut legs: Vec<Value> = Vec::new();
            // The feeds this journey rides, credited only if it's returned.
            let mut feeds: Vec<u16> = Vec::new();
            if let Some(l) = there_leg {
                if let Some(chain) = l.as_array() {
                    legs.extend(chain.iter().cloned());
                } else {
                    legs.push(l);
                }
            }
            for l in &j.legs {
                match l {
                    Leg::Ride {
                        route,
                        trip,
                        day,
                        board,
                        alight,
                        dep,
                        arr,
                        seated,
                    } => {
                        let line = tt.line_of(*route);
                        if !feeds.contains(&line.feed) {
                            feeds.push(line.feed);
                        }
                        let ride = ride_leg(
                            tr,
                            &RideLeg {
                                route: *route,
                                trip: *trip,
                                day: i64::from(*day),
                                board: *board as usize,
                                alight: *alight as usize,
                                dep: *dep,
                                arr: *arr,
                            },
                        );
                        match legs.last_mut() {
                            Some(prev) if *seated && prev["kind"] == ride["kind"] => merge_ride(prev, ride),
                            _ => legs.push(ride),
                        }
                    }
                    Leg::Walk { from, to, secs } => {
                        let (fa, ta) = (tt.coord(*from), tt.coord(*to));
                        let Some(mut leg) = self.transit_transfer(map, tt, *from, *to, control) else {
                            continue 'journeys;
                        };
                        leg["from"]["name"] = json!(tr.name(*from));
                        leg["to"]["name"] = json!(tr.name(*to));
                        leg["from"]["coord"] = json!(round_point(fa));
                        leg["to"]["coord"] = json!(round_point(ta));
                        leg["duration"] = json!(secs);
                        // A walk before the first ride or after the last, from a
                        // stop the rider was already at: it's the way from the start
                        // (to the finish).
                        let before_rides = !legs.iter().any(|l| RIDE_KINDS.contains(&l["kind"].as_str().unwrap_or("")));
                        if before_rides && acc == 0 && leg.get("within").is_none() {
                            leg["from"] = json!({"name": "Start", "coord": round_point(a), "time": Value::Null});
                        }
                        let after_rides = !j.legs.iter().skip_while(|x| !std::ptr::eq(*x, l)).any(|x| matches!(x, Leg::Ride { .. }));
                        if after_rides && egr == 0 && leg.get("within").is_none() {
                            leg["to"] = json!({"name": "Finish", "coord": round_point(b), "time": Value::Null});
                        }
                        legs.push(leg);
                    }
                    _ => {}
                }
            }
            if let Some(l) = back_leg {
                if let Some(chain) = l.as_array() {
                    legs.extend(chain.iter().cloned());
                } else {
                    legs.push(l);
                }
            }
            tidy_names(&mut legs);
            let tz = tr.zone(first);
            let leave_u = tt.unix(leave).div_euclid(60) * 60;
            // To the minute, as a client shows HERE's times (isoformat to the minute).
            let arrive_u = tt.unix(arrive).div_euclid(60) * 60;
            let distance: f64 = legs.iter().map(|l| l["distance"].as_f64().unwrap_or(0.0)).sum();
            options.push((
                leave_u,
                arrive_u,
                j.rides(),
                json!({
                    "leaveAt": plan::local_iso(leave_u, tz, false),
                    "arriveAt": plan::local_iso(arrive_u, tr.zone(last), false),
                    "duration": arrive_u - leave_u,
                    "distance": distance.round(),
                    "rides": j.rides(),
                    "legs": legs,
                    "_feeds": feeds,
                }),
            ));
        }
        if share.is_some() {
            control.request_result().map_err(stopped)?;
        }
        let mut options = choose_final(options, n_options, arriving_by, step_free);
        if options.is_empty() {
            return Err(no_transit());
        }
        // Credit the feeds of the options returned, each once, in their order.
        let mut feeds_used: Vec<u16> = Vec::new();
        for o in &mut options {
            let feeds = o.as_object_mut().and_then(|o| o.remove("_feeds")).unwrap_or_default();
            for f in feeds.as_array().into_iter().flatten().filter_map(Value::as_u64) {
                if !feeds_used.contains(&(f as u16)) {
                    feeds_used.push(f as u16);
                }
            }
        }
        // Base OSM (and Copernicus DEM when the map carries elevation) credits
        // come first, followed by the feeds of the options returned, each once.
        let mut credits = crate::elevation_attribution(&[map]).as_array().cloned().unwrap_or_default();
        crate::journey::transit_share::merge_attribution(&mut credits, &attribution(tt, &feeds_used));
        let mut engine = self.meta(started, Some(settled), &[map]);
        engine["transit"] = json!({
            "builtAt": tt.meta["builtAt"],
            "feeds": tt.meta["feeds"].as_array().into_iter().flatten().filter(|f| !PUBLIC || public_feed(f)).map(|f| json!({"id": f["id"], "validTo": f["validTo"]})).collect::<Vec<_>>(),
            "runs": runs,
            "accessStops": access.stops.len(),
            "egressStops": egress.stops.len(),
            "treesMs": (trees_ms * 10.0).round() / 10.0,
            "raptorMs": (raptor_ms * 10.0).round() / 10.0,
            "legsMs": (legs_started.elapsed().as_secs_f64() * 10000.0).round() / 10.0,
        });
        if let Some(shared) = shared {
            shared.finish(&options, &mut credits, &mut engine, share_ms);
        }
        Ok(json!({"options": options, "attribution": credits, "meta": engine}))
    }
}

/// The options as the rider sees them, their ways routed and their times to
/// the minute: none another beats on leaving, arriving and rides; none much
/// later than the best (earlier, arriving by) without fewer rides; one per
/// leave and arrive time. Soonest arrival first (latest departure first,
/// arriving by), as a client orders them.
pub(super) fn choose_final(mut all: Vec<(i64, i64, usize, Value)>, n: usize, arriving_by: bool, step_free: bool) -> Vec<Value> {
    let unknown = |o: &(i64, i64, usize, Value)| {
        step_free
            && o.3["legs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|l| RIDE_KINDS.contains(&l["kind"].as_str().unwrap_or("")))
                .any(|l| l["stepFree"] != "yes")
    };
    all.sort_by_key(|o| (o.0, o.1, unknown(o), o.2));
    all.dedup_by_key(|o| (o.0, o.1));
    let keys: Vec<(i64, i64, usize)> = all.iter().map(|o| (o.0, o.1, o.2)).collect();
    let beaten = |i: usize| {
        let (l, a, r) = keys[i];
        keys.iter()
            .enumerate()
            .any(|(o, &(ol, oa, or))| o != i && ol >= l && oa <= a && or <= r && (ol, oa, or) != (l, a, r))
    };
    let mut kept: Vec<(i64, i64, usize, Value)> = all.into_iter().enumerate().filter(|(i, _)| !beaten(*i)).map(|(_, o)| o).collect();
    let Some(best) = (if arriving_by {
        kept.iter().map(|o| o.0).max()
    } else {
        kept.iter().map(|o| o.1).min()
    }) else {
        return Vec::new();
    };
    let best_rides = kept
        .iter()
        .filter(|o| if arriving_by { o.0 == best } else { o.1 == best })
        .map(|o| o.2)
        .min()
        .unwrap_or(0);
    kept.retain(|o| {
        let late = if arriving_by { best - o.0 } else { o.1 - best };
        late <= plan::LATE_S || o.2 < best_rides
    });
    if arriving_by {
        kept.sort_by_key(|o| (-o.0, o.1, unknown(o)));
    } else {
        kept.sort_by_key(|o| (o.1, unknown(o), -o.0));
    }
    kept.truncate(n);
    kept.into_iter().map(|o| o.3).collect()
}

// Both passes have already validated and formatted their options. Keep a
// completed share answer even if the optional plain pass exhausts its budget.
pub(super) fn merge_share_answers(
    body: &TransitBody,
    shared: Result<Value, Problem>,
    plain: Result<Value, Problem>,
    started: Instant,
) -> Result<Value, Problem> {
    match (shared, plain) {
        (Ok(mut answer), Ok(plain)) => {
            let options = answer["options"].as_array_mut().unwrap();
            let added_fallback = if let Some(fallback) = plain["options"].as_array().and_then(|a| a.first()).cloned()
                && body.options.unwrap_or(3) >= 2
                && !options.contains(&fallback)
            {
                if options.len() >= body.options.unwrap_or(3) {
                    options.pop();
                }
                options.push(fallback);
                true
            } else {
                false
            };
            sort_journey_options(options, body);
            if added_fallback && let (Some(credits), Some(extra)) = (answer["attribution"].as_array_mut(), plain["attribution"].as_array()) {
                crate::journey::transit_share::merge_attribution(credits, extra);
            }
            // A replaced share option or unmerged plain option may have been
            // the only user of a share system or transit feed.
            let mut used_share = std::collections::HashSet::new();
            let mut used_feeds = std::collections::HashSet::new();
            for leg in answer["options"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|o| o["legs"].as_array().into_iter().flatten())
            {
                if let Some(sys) = leg["vehicle"]["system"].as_str() {
                    used_share.insert(sys.to_owned());
                }
                if let Some(feed) = leg["trip"].as_str().and_then(|t| t.split(':').next()).filter(|s| !s.is_empty()) {
                    used_feeds.insert(feed.to_owned());
                }
            }
            answer["attribution"].as_array_mut().unwrap().retain(|c| {
                let Some(src) = c["source"].as_str() else {
                    return true;
                };
                if let Some(sys) = src.strip_prefix("share:") {
                    used_share.contains(sys)
                } else if let Some(feed) = src.strip_prefix("transit:") {
                    used_feeds.contains(feed)
                } else {
                    true
                }
            });
            answer["meta"]["ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
            Ok(answer)
        }
        (Err(_), Ok(mut plain)) => {
            // Plain transit answers already carry base OSM (plus Copernicus DEM
            // when the map has elevation) and ridden-feed credits.
            plain["meta"]["ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
            Ok(plain)
        }
        (Ok(mut answer), Err(_)) => {
            answer["meta"]["ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
            Ok(answer)
        }
        (shared, Err(e)) => {
            if e.code == "no_transit" {
                shared
            } else {
                Err(e)
            }
        }
    }
}

pub(super) fn sort_journey_options(options: &mut [Value], body: &TransitBody) {
    let step_free = body.street().params.step_free;
    let time = |o: &Value, key: &str| plan::parse_iso(o[key].as_str().unwrap()).unwrap();
    let unknown = |o: &Value| {
        step_free
            && o["legs"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|l| RIDE_KINDS.contains(&l["kind"].as_str().unwrap_or("")))
                .any(|l| l["stepFree"] != "yes")
    };
    if body.arrive_by.is_some() {
        options.sort_by_key(|o| (-time(o, "leaveAt"), time(o, "arriveAt"), unknown(o)));
    } else {
        options.sort_by_key(|o| (time(o, "arriveAt"), unknown(o), -time(o, "leaveAt")));
    }
}

pub(super) fn line_length(pts: &[[f64; 2]]) -> f64 {
    pts.windows(2).map(|w| graph::haversine(w[0], w[1])).sum()
}

pub(super) struct RideLeg {
    pub route: u32,
    pub trip: u32,
    pub day: i64,
    pub board: usize,
    pub alight: usize,
    pub dep: i64,
    pub arr: i64,
}

pub(super) fn ride_leg(tr: &Transit, leg: &RideLeg) -> Value {
    let RideLeg {
        route,
        trip,
        day,
        board,
        alight,
        dep,
        arr,
    } = *leg;
    let tt = &tr.tt;
    let line_i = tt.routes[route as usize].line;
    let line = &tt.lines[line_i as usize];
    let stops = tt.route_stops(route);
    let (s0, s1) = (stops[board], stops[alight]);
    let coords: Vec<[f64; 2]> = tt.shape_between(route, board, alight).into_iter().map(round_point).collect();
    let stop_times: Vec<Value> = (board..=alight)
        .map(|i| {
            let (a, d) = tt.at(trip, day, i);
            let when = if i == board { d } else { a };
            json!({"name": tr.name(stops[i]), "coord": round_point(tt.coord(stops[i])), "time": plan::local_iso(tt.unix(when), tr.zone(stops[i]), true)})
        })
        .collect();
    let headsign = match tt.str(tt.trips[trip as usize].headsign) {
        "" => tr.name(*stops.last().unwrap()).to_string(),
        h => h.to_string(),
    };
    // Worked out at the ride's own time, with a bike or not: yes, no or unknown.
    let bikes_word = bikes::word(plan::bikes_on(tt, &tr.rules, &tr.zones, trip, s0, line_i, dep));
    let feed = &tt.meta["feeds"][line.feed as usize]["id"];
    let day_str = chrono::DateTime::from_timestamp(tt.unix(day * 86_400), 0)
        .map(|d| d.format("%Y%m%d").to_string())
        .unwrap_or_default();
    json!({
        "kind": bikes::shown(line.mode),
        "from": {"name": tr.name(s0), "coord": round_point(tt.coord(s0)), "time": plan::local_iso(tt.unix(dep), tr.zone(s0), true)},
        "to": {"name": tr.name(s1), "coord": round_point(tt.coord(s1)), "time": plan::local_iso(tt.unix(arr), tr.zone(s1), true)},
        "geometry": {"type": "LineString", "coordinates": coords},
        "distance": line_length(&coords).round(),
        "duration": arr - dep,
        "name": tt.str(line.name),
        "short": tt.str(line.short),
        "headsign": headsign,
        "color": colour(line.color),
        "textColor": colour(line.text),
        "stops": stops[board + 1..alight].iter().map(|&s| tr.name(s)).collect::<Vec<_>>(),
        "stopTimes": stop_times,
        "agency": tt.str(line.agency),
        "bikes": bikes_word,
        "stepFree": tt.step_free(trip, s0, s1),
        "trip": format!("{}:{}:{}", feed.as_str().unwrap_or(""), tt.str(tt.gtfs_trip_id[tt.trips[trip as usize].gtfs as usize]), day_str),
        "realtime": false,
    })
}

/// Staying on board (a block): one ride, as a client merges HERE's.
pub(super) fn merge_ride(prev: &mut Value, next: Value) {
    let mut stops = prev["stops"].as_array().cloned().unwrap_or_default();
    stops.push(prev["to"]["name"].clone());
    stops.extend(next["stops"].as_array().cloned().unwrap_or_default());
    prev["stops"] = json!(stops);
    let mut times = prev["stopTimes"].as_array().cloned().unwrap_or_default();
    times.extend(next["stopTimes"].as_array().cloned().unwrap_or_default().into_iter().skip(1));
    prev["stopTimes"] = json!(times);
    let mut coords = prev["geometry"]["coordinates"].as_array().cloned().unwrap_or_default();
    coords.extend(next["geometry"]["coordinates"].as_array().cloned().unwrap_or_default().into_iter().skip(1));
    prev["geometry"] = json!({"type": "LineString", "coordinates": coords});
    let start = prev["from"]["time"].as_str().and_then(plan::parse_iso);
    let end = next["to"]["time"].as_str().and_then(plan::parse_iso);
    if let (Some(s), Some(e)) = (start, end) {
        prev["duration"] = json!(e - s);
    }
    prev["distance"] = json!(prev["distance"].as_f64().unwrap_or(0.0) + next["distance"].as_f64().unwrap_or(0.0));
    prev["to"] = next["to"].clone();
    prev["stepFree"] = json!(match (prev["stepFree"].as_str(), next["stepFree"].as_str()) {
        (Some("no"), _) | (_, Some("no")) => "no",
        (Some("yes"), Some("yes")) => "yes",
        _ => "unknown",
    });
}

/// A client's `tidy_station_names`: a brand suffix every station on the
/// trip's trains shares goes ("Grand Metrolink Station" reads "Grand").
pub(super) fn tidy_names(legs: &mut [Value]) {
    let mut all: Vec<String> = Vec::new();
    for l in legs.iter().filter(|l| l["kind"] == "train") {
        for p in ["from", "to"] {
            all.push(l[p]["name"].as_str().unwrap_or("").to_string());
        }
        for s in l["stops"].as_array().into_iter().flatten() {
            all.push(s.as_str().unwrap_or("").to_string());
        }
    }
    let refs: Vec<&str> = all.iter().map(String::as_str).collect();
    let Some(suffix) = (!refs.is_empty()).then(|| names::shared_suffix(&refs)).flatten() else {
        return;
    };
    for l in legs.iter_mut() {
        for p in ["from", "to"] {
            if let Some(n) = l[p]["name"].as_str() {
                l[p]["name"] = json!(names::strip_suffix(n, &suffix));
            }
        }
        if let Some(stops) = l["stops"].as_array_mut() {
            for s in stops {
                if let Some(n) = s.as_str() {
                    *s = json!(names::strip_suffix(n, &suffix));
                }
            }
        }
        if let Some(times) = l["stopTimes"].as_array_mut() {
            for s in times {
                if let Some(n) = s["name"].as_str() {
                    s["name"] = json!(names::strip_suffix(n, &suffix));
                }
            }
        }
    }
}

pub(super) async fn transit_handler(
    State(app): State<Arc<App>>,
    Extension(grant): Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let access = grant.access;
    let body: TransitBody = match crate::read_gated(&app, &grant, body) {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let street = body.street().clone();
    let what = format!(
        "{} {}",
        crate::street::log_line("transit", &street, 1),
        if body.arrive_by.is_some() { "arrive-by" } else { "leave-at" }
    );
    crate::admission::run(app, what, move |app, control| {
        if access == crate::clients::Access::Public {
            app.transit_controlled::<true>(&body, control)
        } else {
            app.transit_controlled::<false>(&body, control)
        }
        .map(|out| crate::street::with_profile(app, out, &street))
    })
    .await
}

#[cfg(test)]
mod share_merge_tests {
    use super::*;

    fn option(leave: &str, arrive: &str) -> Value {
        json!({"leaveAt":leave,"arriveAt":arrive,"legs":[]})
    }
    fn answer(options: Vec<Value>) -> Value {
        json!({"options":options,"attribution":[],"meta":{}})
    }
    #[test]
    fn fallback_respects_single_slot_and_sorts_both_directions() {
        let early = option("2026-11-14T10:00:00-06:00", "2026-11-14T11:40:00-06:00");
        let late = option("2026-11-14T10:20:00-06:00", "2026-11-14T11:55:00-06:00");
        // Different offsets must compare as instants, not strings.
        let fallback = option("2026-11-14T16:10:00Z", "2026-11-14T17:52:00Z");
        for arriving in [false, true] {
            for n in [1, 3] {
                let body: TransitBody = crate::street::read(json!({"from":[0,0],"to":[1,1],
                    "options":n,"arriveBy":if arriving {Some("2026-11-14T18:00:00Z")} else {None}}))
                .unwrap();
                let shared = if n == 1 { vec![early.clone()] } else { vec![early.clone(), late.clone()] };
                let got = merge_share_answers(&body, Ok(answer(shared)), Ok(answer(vec![fallback.clone()])), Instant::now()).unwrap();
                let expected = if n == 1 {
                    vec![early.clone()]
                } else if arriving {
                    vec![late.clone(), fallback.clone(), early.clone()]
                } else {
                    vec![early.clone(), fallback.clone(), late.clone()]
                };
                assert_eq!(got["options"], json!(expected));
            }
        }
    }
    #[test]
    fn successful_share_survives_every_plain_error() {
        let body: TransitBody = crate::street::read(json!({"from":[0,0],"to":[1,1]})).unwrap();
        let shared = answer(vec![option("2026-11-14T16:00:00Z", "2026-11-14T17:00:00Z")]);
        for error in [
            Problem::bad("plain failed"),
            stopped(sidewinder_core::search::SearchStopped::Exhausted),
            stopped(sidewinder_core::search::SearchStopped::Cancelled),
        ] {
            let got = merge_share_answers(&body, Ok(shared.clone()), Err(error), Instant::now()).unwrap();
            assert_eq!(got["options"], shared["options"]);
        }
    }
    #[test]
    fn fallback_merge_deduplicates_base_and_feed_credits() {
        sidewinder_core::credit::prepare();
        let ele = sidewinder_core::credit::ELEVATION.as_array().unwrap();
        let osm = ele[0].clone();
        let dem = ele[1].clone();
        let feed_a = json!({"source": "transit:a", "feed": "a", "credit": "Feed A", "licence": "CC0-1.0"});
        let feed_b = json!({"source": "transit:b", "feed": "b", "credit": "Feed B", "licence": "CC0-1.0"});
        let share = json!({"source": "share:city", "credit": "City Bike", "licence": "CC0-1.0"});
        let shared_opt = json!({
            "leaveAt": "2026-11-14T10:00:00-06:00",
            "arriveAt": "2026-11-14T11:30:00-06:00",
            "legs": [
                {"kind": "bike", "vehicle": {"system": "city"}},
                {"kind": "train", "trip": "a:t1:20261114"}
            ]
        });
        let plain_opt = json!({
            "leaveAt": "2026-11-14T10:05:00-06:00",
            "arriveAt": "2026-11-14T11:45:00-06:00",
            "legs": [{"kind": "bus", "trip": "b:t2:20261114"}]
        });
        let body: TransitBody = crate::street::read(json!({"from":[0,0],"to":[1,1],"options":3})).unwrap();
        let shared_ans = json!({
            "options": [shared_opt],
            "attribution": [osm.clone(), dem.clone(), feed_a.clone(), share.clone()],
            "meta": {}
        });
        let plain_ans = json!({
            "options": [plain_opt],
            "attribution": [osm.clone(), dem.clone(), feed_a.clone(), feed_b.clone()],
            "meta": {}
        });
        let got = merge_share_answers(&body, Ok(shared_ans), Ok(plain_ans), Instant::now()).unwrap();
        assert_eq!(got["attribution"], json!([osm, dem, feed_a, share, feed_b]));
    }
    #[test]
    fn fallback_merge_prunes_unmerged_plain_and_popped_share_feeds() {
        sidewinder_core::credit::prepare();
        let ele = sidewinder_core::credit::ELEVATION.as_array().unwrap();
        let osm = ele[0].clone();
        let dem = ele[1].clone();
        let feed = |id: &str| json!({"source": format!("transit:{id}"), "feed": id, "credit": format!("Feed {id}"), "licence": "CC0-1.0"});
        let share = |id: &str| json!({"source": format!("share:{id}"), "credit": format!("Bike {id}"), "licence": "CC0-1.0"});
        let kept_share_opt = json!({
            "leaveAt": "2026-11-14T10:00:00-06:00",
            "arriveAt": "2026-11-14T11:20:00-06:00",
            "legs": [
                {"kind": "bike", "vehicle": {"system": "kept-bike"}},
                {"kind": "train", "trip": "kept-feed:t1:20261114"}
            ]
        });
        let popped_share_opt = json!({
            "leaveAt": "2026-11-14T10:10:00-06:00",
            "arriveAt": "2026-11-14T11:35:00-06:00",
            "legs": [
                {"kind": "bike", "vehicle": {"system": "popped-bike"}},
                {"kind": "bus", "trip": "popped-feed:t2:20261114"}
            ]
        });
        let merged_plain_opt = json!({
            "leaveAt": "2026-11-14T10:05:00-06:00",
            "arriveAt": "2026-11-14T11:40:00-06:00",
            "legs": [{"kind": "bus", "trip": "fallback-feed:t3:20261114"}]
        });
        let unmerged_plain_opt = json!({
            "leaveAt": "2026-11-14T10:15:00-06:00",
            "arriveAt": "2026-11-14T11:55:00-06:00",
            "legs": [{"kind": "bus", "trip": "unmerged-feed:t4:20261114"}]
        });
        // options: 2 causes popped_share_opt to be popped for merged_plain_opt,
        // while unmerged_plain_opt (plain["options"][1]) is never added.
        let body: TransitBody = crate::street::read(json!({"from":[0,0],"to":[1,1],"options":2})).unwrap();
        let shared_ans = json!({
            "options": [kept_share_opt, popped_share_opt],
            "attribution": [
                osm.clone(),
                dem.clone(),
                feed("kept-feed"),
                feed("popped-feed"),
                share("kept-bike"),
                share("popped-bike")
            ],
            "meta": {}
        });
        let plain_ans = json!({
            "options": [merged_plain_opt, unmerged_plain_opt],
            "attribution": [
                osm.clone(),
                dem.clone(),
                feed("fallback-feed"),
                feed("unmerged-feed")
            ],
            "meta": {}
        });
        let got = merge_share_answers(&body, Ok(shared_ans), Ok(plain_ans), Instant::now()).unwrap();
        assert_eq!(got["options"].as_array().unwrap().len(), 2);
        assert_eq!(
            got["attribution"],
            json!([osm, dem, feed("kept-feed"), share("kept-bike"), feed("fallback-feed")])
        );
    }
}
