//! Does /v1/isochrone agree with /v1/matrix? For each case, random points on
//! usable streets near the start are asked of the matrix, four a call (so
//! Safer's distance cap is checked for each, as /v1/route would), with the
//! longest band as `maxDuration`, and checked against each band's polygons.
//! cargo run --release -p sidewinder-server --example isochrone_agree -- GRAPH < cases.jsonl
//! A case is {"name", "body": isochrone request, "km": radius for points}
//! (bench/isochrone_cases.py --agree). Prints, per case and band: points in
//! time and inside, in time but outside (never), late but inside, late and
//! outside, and how many of the late-but-inside reach can't get to within the
//! longest band; then how many points are inside a band but not a longer one, and
//! how late the late-but-inside are (seconds past their band).
use serde_json::{Value, json};
use sidewinder_core::cost::Metric;
use sidewinder_core::graph;
use sidewinder_core::snap::Snapper;
use sidewinder_server::{App, IsochroneBody, MatrixBody};
use std::io::{self, BufRead};
use std::path::Path;

/// Ray casting over a GeoJSON MultiPolygon's coordinates.
fn inside(polygons: &Value, p: [f64; 2]) -> bool {
    polygons.as_array().unwrap().iter().any(|polygon| {
        let mut odd = false;
        for ring in polygon.as_array().unwrap() {
            let r: Vec<[f64; 2]> = ring
                .as_array()
                .unwrap()
                .iter()
                .map(|q| [q[0].as_f64().unwrap(), q[1].as_f64().unwrap()])
                .collect();
            for w in r.windows(2) {
                let (a, b) = (w[0], w[1]);
                if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]) {
                    odd = !odd;
                }
            }
        }
        odd
    })
}

struct Random(u64);
impl Random {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let g = Box::leak(Box::new(graph::load(Path::new(&a[1]))?));
    let app = App::new(g).with_workers(1);
    let snapper = Snapper::new(g);
    let mut rng = Random(0x9e37_79b9_7f4a_7c15);
    let mut total = [0usize; 6];
    let mut late: Vec<f64> = Vec::new();
    println!("case,band,in time and inside,in time but outside,late but inside,late and outside,late inside past the longest band,not nested");
    for line in io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line?)?;
        let body = &case["body"];
        let iso: IsochroneBody = sidewinder_server::street::read(body.clone())?;
        let Ok(answer) = app.isochrone(&iso) else { continue };
        // The request's own street choice, as the server reads it.
        let p = &iso.street.as_ref().expect("read sets the street choice").params;
        let m = Metric::lazy(g, app.maps()[0].model(p));
        let from = [body["from"][0].as_f64().unwrap(), body["from"][1].as_f64().unwrap()];
        let km = case["km"].as_f64().unwrap_or(3.0);
        let points: Vec<[f64; 2]> = (0..200)
            .filter_map(|_| {
                let r = (rng.next().sqrt() * km) / 111.0;
                let b = rng.next() * std::f64::consts::TAU;
                let q = [from[0] + r * b.sin() / from[1].to_radians().cos(), from[1] + r * b.cos()];
                snapper.snap(g, &m, q, 200.0).map(|s| s.point)
            })
            .collect();
        let bands = answer["bands"].as_array().unwrap();
        // A few points a call, so reach checks Calm's distance cap for each
        // (as /v1/route would), to the longest band.
        let longest = iso.bands.iter().copied().fold(0.0, f64::max);
        let mut times: Vec<Option<f64>> = Vec::with_capacity(points.len());
        for chunk in points.chunks(4) {
            let mut reach_body = body.clone();
            reach_body.as_object_mut().unwrap().remove("bands");
            reach_body["to"] = json!(chunk);
            reach_body["maxDuration"] = json!(longest);
            let as_reach: MatrixBody = sidewinder_server::street::read(reach_body)?;
            times.extend(
                app.matrix(&as_reach).map_err(|e| anyhow::anyhow!(e.message))?["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["duration"].as_f64()),
            );
        }
        let mut sorted: Vec<&Value> = bands.iter().collect();
        sorted.sort_by(|x, y| x["duration"].as_f64().unwrap_or(0.0).total_cmp(&y["duration"].as_f64().unwrap_or(0.0)));
        let mut not_nested = 0;
        for p in &points {
            let within: Vec<bool> = sorted.iter().map(|b| inside(&b["area"]["coordinates"], *p)).collect();
            not_nested += within.windows(2).filter(|w| w[0] && !w[1]).count();
        }
        for band in &sorted {
            let time = band["duration"].as_f64().unwrap();
            let mut c = [0usize; 5];
            for (p, t) in points.iter().zip(&times) {
                let in_time = t.is_some_and(|t| t <= time);
                let within = inside(&band["area"]["coordinates"], *p);
                c[usize::from(!in_time) * 2 + usize::from(!within)] += 1;
                if let Some(t) = t.filter(|_| !in_time && within) {
                    late.push(t - time);
                }
                if !in_time && within && t.is_none() {
                    c[4] += 1;
                }
            }
            println!(
                "{},{time},{},{},{},{},{},{not_nested}",
                case["name"].as_str().unwrap_or("?"),
                c[0],
                c[1],
                c[2],
                c[3],
                c[4]
            );
            for k in 0..5 {
                total[k] += c[k];
            }
        }
        total[5] += not_nested;
    }
    late.sort_by(f64::total_cmp);
    let q = |f: f64| late.get(((late.len() as f64 - 1.0) * f) as usize).copied().unwrap_or(0.0);
    println!(
        "total,,{},{},{},{},{},{}  (late but inside: {:.1}% of points inside; late by a median {:.0} s, 90% within {:.0} s, most {:.0} s)",
        total[0],
        total[1],
        total[2],
        total[3],
        total[4],
        total[5],
        100.0 * total[2] as f64 / (total[0] + total[2]).max(1) as f64,
        q(0.5),
        q(0.9),
        q(1.0)
    );
    Ok(())
}
