//! Offline car timing experiments. Never writes a map or changes server defaults.
//! GRAPH TRIPS OUT [MOTORWAY_FACTOR [DEFAULT_FACTOR [URBAN_JUNCTIONS_PER_KM2 [REGION]]]]
//! Speed experiments copy car facts in memory (integer km/h, like the build).
//! No landmarks: existing tables need not bound faster experimental speeds.
use serde_json::json;
use sidewinder_core::{
    car,
    cost::{Metric, Params},
    graph, kinds,
    plan::Planner,
    snap::Snapper,
};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

fn xy(p: [f64; 2]) -> (f64, f64) {
    (p[0] * 111_195.0 * 37f64.to_radians().cos(), p[1] * 111_195.0)
}
fn cell(p: [f64; 2]) -> (i32, i32) {
    let (x, y) = xy(p);
    ((x / 1000.0).floor() as i32, (y / 1000.0).floor() as i32)
}
fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    anyhow::ensure!(a.len() >= 4, "GRAPH TRIPS OUT [MOTORWAY_FACTOR DEFAULT_FACTOR URBAN_DENSITY REGION]");
    let factor = |i: usize, default: f64| a.get(i).map_or(Ok(default), |s| s.parse::<f64>());
    let motorway = factor(4, 1.0)?;
    let default = factor(5, 1.0)?;
    let threshold = factor(6, 0.0)?;
    let region = a.get(7).map_or("MO", String::as_str);
    anyhow::ensure!(motorway > 0.0 && default > 0.0 && threshold >= 0.0, "positive factors required");
    let mut g = graph::load(Path::new(&a[1]))?;
    let mut grid: HashMap<(i32, i32), Vec<[f64; 2]>> = HashMap::new();
    if threshold > 0.0 {
        for v in 0..g.n_nodes() as u32 {
            // Exclude private/service driveways, ramps, and motorway junctions.
            let arms = g
                .out_arcs(v)
                .iter()
                .filter(|&&de| {
                    let w = g.way_of(de);
                    w.link == 0
                        && matches!(
                            w.rc(),
                            kinds::RoadClass::Trunk
                                | kinds::RoadClass::Primary
                                | kinds::RoadClass::Secondary
                                | kinds::RoadClass::Tertiary
                                | kinds::RoadClass::Residential
                                | kinds::RoadClass::Unclassified
                                | kinds::RoadClass::Road
                        )
                        && car::way(&g, de)
                            .is_some_and(|c| (c.fwd > 0 || c.bwd > 0) && c.flags & (car::CAR_ENDS_ONLY | car::CAR_ENDS_FWD | car::CAR_ENDS_BWD) == 0)
                })
                .take(3)
                .count();
            if arms == 3 {
                let p = g.coord(v);
                grid.entry(cell(p)).or_default().push(p);
            }
        }
    }
    // Length-weighted mean of edge-midpoint density, once per retained way.
    let mut density = vec![(0.0f64, 0.0f64); g.ways.len()];
    if threshold > 0.0 {
        for e in 0..g.n_edges() {
            let wi = g.edge_way[e] as usize;
            let w = &g.ways[wi];
            if w.link != 0 || w.maxspeed(false).is_some() && w.maxspeed(true).is_some() {
                continue;
            }
            if !matches!(
                w.rc(),
                kinds::RoadClass::Trunk
                    | kinds::RoadClass::Primary
                    | kinds::RoadClass::Secondary
                    | kinds::RoadClass::Tertiary
                    | kinds::RoadClass::Residential
                    | kinds::RoadClass::Unclassified
                    | kinds::RoadClass::Road
            ) {
                continue;
            }
            let p = g.coord(g.tail(e as u32 * 2));
            let q = g.coord(g.head(e as u32 * 2));
            let mid = [(p[0] + q[0]) * 0.5, (p[1] + q[1]) * 0.5];
            let (cx, cy) = cell(mid);
            let mut n = 0;
            for dx in -2..=2 {
                for dy in -2..=2 {
                    if let Some(points) = grid.get(&(cx + dx, cy + dy)) {
                        n += points.iter().filter(|&&p| sidewinder_core::geo::haversine(p, mid) <= 1000.0).count();
                    }
                }
            }
            density[wi].0 += n as f64 / std::f64::consts::PI * f64::from(g.edge_len[e]);
            density[wi].1 += f64::from(g.edge_len[e]);
        }
    }
    let mut facts = g.car_ways.to_vec();
    let mut changed = 0;
    let mut urban_ways = 0;
    for (i, c) in facts.iter_mut().enumerate() {
        let w = &g.ways[i];
        if c.flags & car::CAR_FERRY != 0 {
            continue;
        }
        let urban = density[i].1 > 0.0 && density[i].0 / density[i].1 >= threshold;
        if urban && threshold > 0.0 {
            urban_ways += 1;
        }
        for (back, v) in [(false, &mut c.fwd), (true, &mut c.bwd)] {
            if *v == 0 {
                continue;
            }
            let old = *v;
            let mut speed = f64::from(old);
            if w.rc() == kinds::RoadClass::Motorway && w.link == 0 {
                speed *= motorway;
            }
            if w.maxspeed(back).is_none() {
                speed *= default;
            }
            if threshold > 0.0 && w.maxspeed(back).is_none() && density[i].1 > 0.0 {
                // MO has no general urban entry: keep its class default in town.
                // Restrict increases to ordinary defaults, retaining surface/advisory caps.
                let expected = match w.rc() {
                    kinds::RoadClass::Trunk => 70,
                    kinds::RoadClass::Primary => 65,
                    kinds::RoadClass::Secondary => 60,
                    kinds::RoadClass::Tertiary => 50,
                    kinds::RoadClass::Residential | kinds::RoadClass::Unclassified => 30,
                    _ => 20,
                };
                if old == expected {
                    speed = if urban {
                        if region == "CA" { 25.0 * 1.609344 * 0.9 } else { f64::from(old) }
                    } else {
                        (if region == "CA" { 55.0 } else { 60.0 }) * 1.609344 * 0.9
                    };
                }
            }
            // Reapply build surface caps: an unposted residential default can
            // equal its surface cap, so equality alone cannot preserve it.
            let cap = match g.name(w.surface) {
                "paving_stones" => 60.0,
                "compacted" | "fine_gravel" => 50.0,
                "gravel" => 40.0,
                "unpaved" | "cobblestone" | "dirt" | "ground" | "wood" => 30.0,
                "sand" | "grass" => 20.0,
                _ => 150.0,
            };
            speed = speed.min(cap);
            *v = speed.round().clamp(1.0, 150.0) as u8;
            changed += usize::from(*v != old);
        }
    }
    g.car_ways = Box::leak(facts.into_boxed_slice());
    let m = Metric::cached(&g, Params::builtin("car", None)?);
    let snapper = Snapper::new(&g);
    let trips: BTreeMap<String, Vec<[f64; 2]>> = serde_json::from_str(&std::fs::read_to_string(&a[2])?)?;
    let mut out = BTreeMap::new();
    for (name, pts) in trips {
        let mut planner = Planner::new(&g, &m, &snapper);
        let r = planner.plan_capped(pts[0], *pts.last().unwrap())?;
        let mut components: BTreeMap<String, f64> = BTreeMap::new();
        let mut pieces = Vec::new();
        let mut previous = None;
        for p in &r.pieces {
            let w = g.way_of(p.de);
            let secs = f64::from(m.seconds(p.de)) * p.len / f64::from(g.edge_len[(p.de >> 1) as usize]);
            let posted = w.maxspeed(p.de & 1 != 0).is_some();
            let key = format!(
                "{}{}:{}",
                w.rc().name(),
                if w.link != 0 { "_link" } else { "" },
                if posted { "posted" } else { "default" }
            );
            *components.entry(key.clone()).or_default() += secs;
            if let Some(before) = previous {
                let flags = g.node_flags[g.head(before) as usize];
                let k = car::knobs();
                let (kind, wait) = if flags & u32::from(kinds::N_SIGNALS) != 0 {
                    let duplicate =
                        g.edge_len[(before >> 1) as usize] < k.signal_cluster_m && g.node_flags[g.tail(before) as usize] & u32::from(kinds::N_SIGNALS) != 0;
                    ("signal", if duplicate { 0.0 } else { k.signal })
                } else if flags & u32::from(kinds::N_STOP | kinds::N_STOP_ALL) != 0 {
                    ("stop", k.stop)
                } else if flags & u32::from(kinds::N_GIVE_WAY) != 0 {
                    ("give_way", k.give_way)
                } else {
                    ("none", 0.0)
                };
                *components.entry(kind.into()).or_default() += f64::from(wait);
                *components.entry("turn".into()).or_default() += f64::from(m.turn(before, p.de) - wait);
            }
            previous = Some(p.de);
            pieces.push(json!({"key":key,"seconds":secs,"metres":p.len,"way":w.osm_id}));
        }
        let sum: f64 = components.values().sum();
        anyhow::ensure!((sum - r.time).abs() < 0.2, "{name}: components {sum} != {}", r.time);
        out.insert(
            name,
            json!({"distance":r.distance,"time":r.time*1000.0,"coords":r.coords,"settled":r.settled,"components":components,"pieces":pieces}),
        );
    }
    std::fs::write(&a[3], serde_json::to_vec(&out)?)?;
    eprintln!(
        "{} trips; {changed} changed directions; {urban_ways} urban ways; {} car ways",
        out.len(),
        g.car_ways.len()
    );
    Ok(())
}
