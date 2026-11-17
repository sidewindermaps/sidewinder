//! Offline audit of supplied graphs. Writes one JSON record per check to stdout.
//! Run from the repository root: bounds_audit missouri [edges|routes|area-order].
//! `numeric` lists walking-bound witnesses; `snaps FILE` checks saved requests;
//! `extra FILE` compares another JSON map of trip names to coordinate lists.
use anyhow::Result;
use serde_json::{Value, json};
use sidewinder_core::{
    cost::{self, Metric, Params},
    graph::{self, Graph},
    landmarks,
    search::{Found, LOWER_BOUND_SCALE, Search, Snap},
    snap::Snapper,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Instant,
};

fn requests() -> Vec<(String, Params)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for mode in ["bike", "foot"] {
        for profile in ["calm", "direct", "explore", "alleycat"] {
            for hills in ["any", "avoid", "seek"] {
                for bits in 0..16 {
                    let Ok(p) = Params::for_request(mode, profile, bits & 1 != 0, bits & 2 != 0, hills, bits & 4 != 0, bits & 8 != 0) else {
                        continue;
                    };
                    if seen.insert(serde_json::to_string(&p).unwrap()) {
                        out.push((format!("{mode}/{profile}/{hills}/{bits}"), p));
                    }
                }
            }
        }
    }
    out
}

fn edges(g: &Graph, sets: &[std::sync::Arc<landmarks::Landmarks>], region: &str) {
    // Full edge scans for the shipped base profiles and every existing table;
    // evenly spaced 50k directed edges for every unique rider combination.
    for (label, p) in requests() {
        let m = Metric::lazy(g, p.clone());
        let base = Metric::lazy(g, cost::profile_only(&p));
        let plain = !p.new_rider && !p.cargo && !p.prefer_alleys && !p.step_free && p.hills == "any";
        let stride = if plain { 1 } else { (g.n_edges() * 2 / 50_000).max(1) };
        let (mut finite, mut failures, mut settings_failures) = (0, 0, 0);
        let (mut maximum, mut settings_maximum) = (0.0f32, 0.0f32);
        for de in (0..g.n_edges() as u32 * 2).step_by(stride) {
            let w = m.weight(de);
            if !w.is_finite() {
                continue;
            }
            finite += 1;
            let excess = m.min_per_m * g.edge_len[de as usize / 2] * LOWER_BOUND_SCALE - w;
            if excess > 1e-5 {
                failures += 1;
                maximum = maximum.max(excess);
            }
            let excess = base.weight(de) / cost::modifier_factor_max(&p) - w;
            if excess > 1e-5 {
                settings_failures += 1;
                settings_maximum = settings_maximum.max(excess);
            }
        }
        println!(
            "{}",
            json!({"kind":"edges","region":region,"model":label,"stride":stride,"finite":finite,"lower_bound":m.min_per_m,"failures":failures,"max_excess":maximum,"settings_failures":settings_failures,"settings_max_excess":settings_maximum})
        );
    }
    for (i, lm) in sets.iter().enumerate() {
        let m = Metric::cached(g, lm.params.clone());
        let all: Vec<_> = (0..lm.nodes.len()).collect();
        let (mut finite, mut failures, mut maximum, mut worst) = (0, 0, 0.0f32, 0);
        for de in 0..g.n_edges() as u32 * 2 {
            let w = m.weight(de);
            if !w.is_finite() {
                continue;
            }
            finite += 1;
            let b = lm.bound(g.tail(de), g.head(de), &all);
            if b > w + 1e-5 {
                failures += 1;
                if b - w > maximum {
                    maximum = b - w;
                    worst = de;
                }
            }
        }
        println!(
            "{}",
            json!({"kind":"alt_edges","region":region,"set":i,"params":lm.params,"finite":finite,"failures":failures,"max_excess":maximum,"worst_direction":worst,"worst_way":g.way_of(worst).osm_id,"worst_weight":m.weight(worst),"worst_bound":lm.bound(g.tail(worst),g.head(worst),&all),"worst_area":g.area(worst as usize/2)})
        );
    }
}

fn numeric(g: &Graph) {
    let m = Metric::lazy(g, Params::builtin("walk-direct", None).unwrap());
    for de in 0..g.n_edges() as u32 * 2 {
        let w = m.weight(de);
        let h = m.min_per_m * g.edge_len[de as usize / 2] * LOWER_BOUND_SCALE;
        if h > w + 1e-5 {
            let way = g.way_of(de);
            println!(
                "{}",
                json!({"direction":de,"way":way.osm_id,"length":g.edge_len[de as usize/2],"k":m.min_per_m,"bound":h,"weight":w,"from":g.coord(g.tail(de)),"to":g.coord(g.head(de)),"foot_priority":way.foot_priority,"foot_net":way.foot_net,"road_class":way.road_class,"ferry":way.has(graph::W_FERRY),"duration":way.bike_speed_fwd})
            );
        }
    }
}

fn snaps(g: &Graph, file: &str) -> Result<()> {
    let snapper = Snapper::new(g);
    let mut requests = 0;
    let mut checked = 0;
    let mut violations = 0;
    let mut maximum = 0.0f32;
    for line in std::fs::read_to_string(file)?.lines() {
        let r: Value = serde_json::from_str(line)?;
        if r["kind"] != "route" || r["exact"].is_null() {
            continue;
        }
        let label = r["model"].as_str().unwrap();
        let parts: Vec<_> = label.split('/').collect();
        let bits: u32 = parts[3].parse()?;
        let p = Params::for_request(parts[0], parts[1], bits & 1 != 0, bits & 2 != 0, parts[2], bits & 4 != 0, bits & 8 != 0)?;
        let m = Metric::lazy(g, p);
        let k = r["k"].as_f64().unwrap() as f32;
        let points: Vec<[f64; 2]> = serde_json::from_value(r["points"].clone())?;
        requests += 1;
        for point in points {
            let s = snapper.snap(g, &m, point, 500.0).unwrap();
            for (de, share) in [(s.edge * 2, s.frac), (s.edge * 2 + 1, 1.0 - s.frac)] {
                if !m.usable(de) {
                    continue;
                }
                checked += 1;
                let h = graph::haversine(g.coord(g.tail(de)), s.point) as f32 * k * LOWER_BOUND_SCALE;
                let actual = (f64::from(m.weight(de)) * share) as f32;
                if h > actual {
                    violations += 1;
                    maximum = maximum.max(h - actual);
                }
            }
        }
    }
    println!(
        "{}",
        json!({"kind":"snaps","requests":requests,"endpoint_bounds":checked,"violations":violations,"max_excess":maximum})
    );
    Ok(())
}

fn trips(region: &str) -> Result<BTreeMap<String, Vec<[f64; 2]>>> {
    let mut out = BTreeMap::new();
    let files = if region == "missouri" {
        vec!["bike_trips", "bike_trips_holdout", "walk_trips", "long_trips", "outskirts_trips"]
    } else {
        vec!["ca_trips"]
    };
    for file in files {
        let value: Value = serde_json::from_slice(&std::fs::read(format!("bench/{file}.json"))?)?;
        if let Ok(ts) = serde_json::from_value::<BTreeMap<String, Vec<[f64; 2]>>>(value) {
            for (name, pts) in ts {
                out.insert(format!("{file}/{name}"), pts);
            }
        }
    }
    let value: Value = serde_json::from_slice(&std::fs::read("bench/dense_trips.json")?)?;
    let dense: BTreeMap<String, Vec<[f64; 2]>> = serde_json::from_value(value[region].clone())?;
    for (name, pts) in dense {
        out.insert(format!("dense_trips/{name}"), pts);
    }
    Ok(out)
}

fn path_cost(g: &Graph, m: &Metric, f: &Found, a: &Snap, b: &Snap) -> f64 {
    let mut cost = 0.0;
    for (i, &de) in f.des.iter().enumerate() {
        let share = if f.same_edge {
            (a.frac - b.frac).abs()
        } else if i == 0 {
            if de & 1 == 0 { 1.0 - a.frac } else { a.frac }
        } else if i + 1 == f.des.len() {
            if de & 1 == 0 { b.frac } else { 1.0 - b.frac }
        } else {
            1.0
        };
        cost += f64::from(m.weight(de)) * share;
        if i > 0 {
            cost += f64::from(m.turn(f.des[i - 1], de));
        }
        assert!(de as usize / 2 < g.n_edges());
    }
    cost
}

fn routes(g: &Graph, sets: &[std::sync::Arc<landmarks::Landmarks>], region: &str, area_order: bool, extra_trips: Option<&str>) -> Result<()> {
    let snapper = Snapper::new(g);
    let mut bbox = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
    for &[x, y] in g.node_coord {
        bbox = [bbox[0].min(x), bbox[1].min(y), bbox[2].max(x), bbox[3].max(y)];
    }
    let within =
        |p: [f64; 2]| p[0] >= graph::to_deg(bbox[0]) && p[1] >= graph::to_deg(bbox[1]) && p[0] <= graph::to_deg(bbox[2]) && p[1] <= graph::to_deg(bbox[3]);
    let mut all_trips = BTreeMap::new();
    let input = match extra_trips {
        Some(file) => serde_json::from_slice(&std::fs::read(file)?)?,
        None => trips(region)?,
    };
    for (name, pts) in input {
        for (i, pair) in pts.windows(2).enumerate() {
            if within(pair[0]) && within(pair[1]) {
                all_trips.insert(format!("{name}/{i}"), pair.to_vec());
            }
        }
    }
    let mut search = Search::new(g);
    let mut seed = 0x5eed1234u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut random = Vec::new();
    // Local and regional legs near eight fixed bench anchors, independent of
    // metric. Snap the same geographic requests per setting, then freeze snaps
    // for the Dijkstra comparison.
    let anchors: Vec<_> = all_trips.values().map(|p| p[0]).collect();
    for i in 0..24 {
        let a = anchors[i % anchors.len()];
        let size = if i < 16 { 0.06 } else { 0.35 };
        let mut offset = || (next() % 20001) as f64 / 10000.0 - 1.0;
        random.push((
            format!("random/{i}"),
            vec![
                [a[0] + size * offset(), a[1] + size * offset()],
                [a[0] + size * offset(), a[1] + size * offset()],
            ],
        ));
    }
    for (label, p) in requests() {
        if area_order && (p.foot || p.rules != "gh-fun") {
            continue;
        }
        let plain = !p.new_rider && !p.cargo && !p.prefer_alleys && !p.step_free && p.hills == "any";
        let lazy_k = Metric::lazy(g, p.clone()).min_per_m;
        let mut m = Metric::cached(g, p.clone()).with_landmarks(sets);
        // Cached weights speed the oracle, but keep the production heuristic:
        // requests with settings and every walk use the rule-derived bound.
        if p.foot || !plain {
            m.min_per_m = lazy_k;
        }
        let k = m.min_per_m;
        let landmarks = m.alt.clone();
        let mut chosen: Vec<_> = all_trips.iter().map(|(n, p)| (n.clone(), p.clone())).collect();
        if !plain {
            // All combinations: four city bench trips and two long bench trips.
            let (short, long): (Vec<_>, Vec<_>) = chosen.into_iter().partition(|(_, p)| graph::haversine(p[0], *p.last().unwrap()) < 25_000.0);
            chosen = short.into_iter().take(4).chain(long.into_iter().take(2)).collect();
        }
        if extra_trips.is_none() {
            chosen.extend(random.iter().take(if plain { 24 } else { 4 }).cloned());
        }
        for (name, pts) in chosen {
            for (leg, pair) in pts.windows(2).enumerate() {
                let (Some(a), Some(b)) = (snapper.snap(g, &m, pair[0], 500.0), snapper.snap(g, &m, pair[1], 500.0)) else {
                    println!("{}", json!({"kind":"route","region":region,"model":label,"trip":name,"leg":leg,"error":"snap"}));
                    continue;
                };
                let t = Instant::now();
                m.alt = None;
                m.min_per_m = 0.0;
                m.p.long_leg_weight = 1.0;
                let exact = search.route(g, &m, &a, &b);
                let gave_up = search.gave_up;
                let exact_ms = t.elapsed().as_secs_f64() * 1000.0;
                m.alt = landmarks.clone();
                m.min_per_m = k;
                let astar = search.route(g, &m, &a, &b);
                m.p.long_leg_weight = p.long_leg_weight;
                let weighted = if graph::haversine(a.point, b.point) >= f64::from(p.long_leg_m) && p.long_leg_weight > 1.0 {
                    search.route(g, &m, &a, &b)
                } else {
                    None
                };
                let mut max_h_excess = 0.0f64;
                let mut max_alt_excess = 0.0f64;
                if let Some(f) = &exact {
                    let active = landmarks
                        .as_ref()
                        .map(|(lm, _)| lm.active(g.edge_from[a.edge as usize], g.edge_from[b.edge as usize]));
                    let mut remaining = 0.0f64;
                    if !f.same_edge {
                        for i in (1..f.des.len()).rev() {
                            let de = f.des[i];
                            let share = if i + 1 == f.des.len() {
                                if de & 1 == 0 { b.frac } else { 1.0 - b.frac }
                            } else {
                                1.0
                            };
                            remaining += f64::from(m.weight(de)) * share + f64::from(m.turn(f.des[i - 1], de));
                            let v = g.head(f.des[i - 1]);
                            let straight = graph::haversine(g.coord(v), b.point) as f32 * k;
                            let alt = landmarks.as_ref().map_or(0.0, |(lm, div)| {
                                lm.bound(v, g.edge_from[b.edge as usize], active.as_ref().unwrap()).min(lm.bound(
                                    v,
                                    g.edge_to[b.edge as usize],
                                    active.as_ref().unwrap(),
                                )) / div
                            });
                            max_h_excess = max_h_excess.max(f64::from(straight.max(alt) * LOWER_BOUND_SCALE) - remaining);
                            max_alt_excess = max_alt_excess.max(f64::from(alt * LOWER_BOUND_SCALE) - remaining);
                        }
                    }
                }
                let mut straight_only = None;
                if let (Some(e), Some(a_star)) = (&exact, &astar)
                    && a_star.weight > e.weight + 0.01
                {
                    m.alt = None;
                    m.p.long_leg_weight = 1.0;
                    straight_only = search.route(g, &m, &a, &b);
                }
                let entry = |f: &Option<Found>| {
                    f.as_ref()
                        .map(|f| json!({"weight":f.weight,"rescore":path_cost(g,&m,f,&a,&b),"settled":f.settled}))
                };
                println!(
                    "{}",
                    json!({"kind":"route","region":region,"model":label,"trip":name,"leg":leg,"points":pair,"exact":entry(&exact),"exact_ms":exact_ms,"exact_gave_up":gave_up,"astar":entry(&astar),"weighted":entry(&weighted),"straight_only":entry(&straight_only),"heuristic_excess_on_exact_path":max_h_excess,"alt_excess_on_exact_path":max_alt_excess,"alt_fit":landmarks::fit(sets,&p),"k":k})
                );
                m.alt = landmarks.clone();
                m.p.long_leg_weight = p.long_leg_weight;
            }
        }
        eprintln!("{region} {label} complete");
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let region = args.get(1).map(String::as_str).unwrap_or("missouri");
    let path = format!("data/graphs/{region}.byway");
    let mut g = graph::load(Path::new(&path))?;
    let area_order = args.get(2).is_some_and(|x| x == "area-order");
    let sets = if area_order {
        let area = g.edge_area;
        g.edge_area = &[];
        let path = format!("target/bounds-audit/{region}-before-areas.alt");
        let mut builder = landmarks::Builder::new(Path::new(&path), 1)?;
        builder.add(&g, &Metric::cached(&g, Params::builtin("explore", None)?), landmarks::EXPLORE_COUNT)?;
        builder.finish()?;
        g.edge_area = area;
        landmarks::load(Path::new(&path), &g)?
    } else {
        landmarks::load(&landmarks::path_for(Path::new(&path)), &g)?
    };
    println!(
        "{}",
        json!({"kind":"graph","region":region,"nodes":g.n_nodes(),"edges":g.n_edges(),"areas":g.edge_area.len(),"meta":g.meta(),"sets":sets.iter().map(|l|&l.params).collect::<Vec<_>>()})
    );
    match args.get(2).map(String::as_str) {
        Some("edges") => edges(&g, &sets, region),
        Some("numeric") => numeric(&g),
        Some("snaps") => snaps(&g, args.get(3).expect("snaps needs a route JSONL file"))?,
        _ => routes(
            &g,
            &sets,
            region,
            area_order,
            if args.get(2).is_some_and(|x| x == "extra") {
                args.get(3).map(String::as_str)
            } else {
                None
            },
        )?,
    }
    Ok(())
}
