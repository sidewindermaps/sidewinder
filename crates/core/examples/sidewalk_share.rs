//! How much of a walk is in a street's roadway where a sidewalk is mapped
//! beside it: random walks around a centre, each model routed, and every
//! metre on a road (not a path, crossing, living or pedestrian street)
//! sampled every 5 m for a sidewalk (`footway=sidewalk`) within 15 m running
//! within 30 degrees of it.
//! cargo run --release -p sidewinder-core --example sidewalk_share -- graph.byway LON,LAT N SEED MODEL[:PARAMS]...
use sidewinder_core::{cost, geo, graph, kinds::RoadClass, plan::Planner, snap};

fn metres(a: [f64; 2], b: [f64; 2]) -> f64 {
    geo::haversine(a, b)
}

fn bearing(a: [f64; 2], b: [f64; 2]) -> f64 {
    let kx = a[1].to_radians().cos();
    ((b[0] - a[0]) * kx).atan2(b[1] - a[1]).to_degrees()
}

fn parallel(a: f64, b: f64) -> bool {
    let d = (a - b).rem_euclid(180.0);
    d.min(180.0 - d) <= 30.0
}

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let g = graph::load(std::path::Path::new(&a[1]))?;
    let c: Vec<f64> = a[2].split(',').map(|s| s.parse().unwrap()).collect();
    let n: usize = a[3].parse()?;
    let mut seed: u64 = a[4].parse()?;
    let snapper = snap::Snapper::new(&g);
    let mut rand = move || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 11) as f64) / ((1u64 << 53) as f64)
    };
    // Trips: both ends within 4 km of the centre, 0.6 to 2.5 km apart.
    let mut trips = Vec::new();
    while trips.len() < n {
        let p = |r: &mut dyn FnMut() -> f64| [c[0] + (r() - 0.5) * 0.09, c[1] + (r() - 0.5) * 0.07];
        let (x, y) = (p(&mut rand), p(&mut rand));
        let d = metres(x, y);
        if (600.0..2500.0).contains(&d) {
            trips.push((x, y));
        }
    }
    let probe = cost::Metric::new(&g, cost::Params::builtin("walk-direct", None)?);
    let mut memo = std::collections::HashMap::new();
    let mut sidewalk_near = |pt: [f64; 2], b: f64| -> bool {
        let key = ((pt[0] * 1e5) as i64, (pt[1] * 1e5) as i64, (b.rem_euclid(180.0) / 15.0) as i64);
        *memo.entry(key).or_insert_with(|| {
            snapper.within_radius(&g, &probe, pt, 15.0).into_iter().any(|e| {
                if !g.ways[g.edge_way[e as usize] as usize].has2(graph::W2_SIDEWALK) {
                    return false;
                }
                let pts: Vec<[f64; 2]> = g.edge_points(e as usize).iter().map(|q| [geo::to_deg(q[0]), geo::to_deg(q[1])]).collect();
                pts.windows(2)
                    .min_by(|s, t| {
                        let m = |w: &[[f64; 2]]| metres(pt, [(w[0][0] + w[1][0]) / 2.0, (w[0][1] + w[1][1]) / 2.0]);
                        m(s).total_cmp(&m(t))
                    })
                    .is_some_and(|w| parallel(bearing(w[0], w[1]), b))
            })
        })
    };
    for spec in &a[5..] {
        let (model, params) = spec.split_once(':').map_or((spec.as_str(), None), |(m, p)| (m, Some(p)));
        let m = cost::Metric::new(&g, cost::Params::builtin(model, params)?);
        let (mut total, mut road, mut beside, mut routed, mut with_beside) = (0.0, 0.0, 0.0, 0, 0);
        let mut by_level = [0.0f64; 3];
        let mut lines = Vec::new();
        for &(x, y) in &trips {
            let mut planner = Planner::new(&g, &m, &snapper);
            let Ok(r) = planner.plan_capped(x, y) else {
                lines.push(String::new());
                continue;
            };
            routed += 1;
            total += r.distance;
            let mut this = 0.0;
            let mut ways = Vec::new();
            for pc in &r.pieces {
                let w = g.way_of(pc.de);
                ways.push(w.osm_id);
                if w.rc().is_path() || w.has2(graph::W2_CROSSING) || matches!(w.rc(), RoadClass::LivingStreet | RoadClass::Pedestrian) {
                    continue;
                }
                road += pc.len;
                for s in pc.pts.windows(2) {
                    let len = metres(s[0], s[1]);
                    let b = bearing(s[0], s[1]);
                    let k = (len / 5.0).ceil().max(1.0) as usize;
                    for i in 0..k {
                        let t = (i as f64 + 0.5) / k as f64;
                        let pt = [s[0][0] + (s[1][0] - s[0][0]) * t, s[0][1] + (s[1][1] - s[0][1]) * t];
                        if sidewalk_near(pt, b) {
                            this += len / k as f64;
                            by_level[w.level as usize] += len / k as f64;
                        }
                    }
                }
            }
            beside += this;
            if this >= 20.0 {
                with_beside += 1;
            }
            lines.push(format!("{:.0} {:.0} {:?}", r.distance, this, ways));
        }
        println!(
            "{spec}: {routed}/{n} routed, {:.1} km, on roads {:.1}%, in a roadway beside a mapped sidewalk {:.2}% ({:.2} km), walks with 20 m or more of it {with_beside}; by traffic (km) {:.1?}",
            total / 1000.0,
            100.0 * road / total,
            100.0 * beside / total,
            beside / 1000.0,
            by_level.map(|v| v / 1000.0)
        );
        if std::env::var("SHARE_OUT").is_ok() {
            let path = format!("{}-{}.txt", std::env::var("SHARE_OUT")?, spec.replace([':', '{', '}', '"', ',', ' '], "_"));
            std::fs::write(path, lines.join("\n"))?;
        }
    }
    Ok(())
}
