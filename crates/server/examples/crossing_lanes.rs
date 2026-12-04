//! How many crossings' `lanes` change when one-way is read from the map's car
//! facts instead of inferred from bike directions and the traffic level
//! (a client, #150), on the bench's trips.
//!
//!     cargo run --release -p sidewinder-server --example crossing_lanes -- GRAPH bench
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sidewinder_core::graph;
use sidewinder_server::{App, RouteBody};
use std::path::Path;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().context("graph")?;
    let bench = args.next().context("bench directory")?;
    let g = Box::leak(Box::new(graph::load(Path::new(&path))?));
    anyhow::ensure!(!g.car_ways.is_empty(), "this map has no car facts");
    // The same map without them: one-way is inferred.
    let bare = Box::leak(Box::new(graph::Graph { car_ways: &[], ..g.clone() }));
    let (with, without) = (App::new(g).with_workers(1), App::new(bare).with_workers(1));
    let mut total = [[0usize; 3]; 3];
    for (i, (file, mode)) in [("bike_trips.json", "bike"), ("bike_trips_holdout.json", "bike"), ("walk_trips.json", "walk")]
        .iter()
        .enumerate()
    {
        let trips: serde_json::Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(Path::new(&bench).join(file))?)?;
        for (name, pts) in trips.iter().filter(|(k, _)| !k.contains(':')) {
            let pts = pts.as_array().unwrap();
            let body: RouteBody = sidewinder_server::street::read(
                json!({"waypoints": [pts[0], pts[pts.len() - 1]], "mode": mode, "profile": if *mode == "walk" { "chill" } else { "safer" }}),
            )?;
            let (a, b) = (with.route(&body), without.route(&body));
            let (Ok(a), Ok(b)) = (a, b) else { continue };
            let (ca, cb) = (a["crossings"].as_array().unwrap(), b["crossings"].as_array().unwrap());
            anyhow::ensure!(ca.len() == cb.len(), "{name}: crossings differ in number");
            for (x, y) in ca.iter().zip(cb) {
                anyhow::ensure!(
                    x["coord"] == y["coord"] && x["class"] == y["class"] && x["maxspeed"] == y["maxspeed"],
                    "{name}: crossings differ beyond lanes"
                );
                total[i][0] += 1;
                if x["light"] == false {
                    total[i][1] += 1;
                }
                if x["lanes"] != y["lanes"] {
                    total[i][2] += 1;
                    println!(
                        "{file} | {name} | {} {} unlit={} | car facts {} | inferred {}",
                        x["street"],
                        x["class"],
                        x["light"] == false,
                        x["lanes"],
                        y["lanes"]
                    );
                }
            }
        }
    }
    for (i, set) in ["bike bench", "bike holdout", "walk"].iter().enumerate() {
        println!("{set}: {} crossings, {} unlit, {} change lanes", total[i][0], total[i][1], total[i][2]);
    }
    // The whole map: every way a crossing can be of (trunk to tertiary, not quiet,
    // no link, lanes tagged), car facts against inference.
    use sidewinder_core::kinds::{QUIET, RoadClass};
    let (mut seen, mut ways, mut agree) = (std::collections::HashSet::new(), 0usize, 0usize);
    let (mut car_only, mut inferred_only, mut car_only_wide, mut inferred_only_wide) = (0usize, 0usize, 0usize, 0usize);
    for e in 0..g.n_edges() {
        let de = (e * 2) as u32;
        let w = g.way_of(de);
        let street = matches!(w.rc(), RoadClass::Trunk | RoadClass::Primary | RoadClass::Secondary | RoadClass::Tertiary) && w.level != QUIET && w.link == 0;
        let Some(c) = sidewinder_core::car::way(g, de) else { continue };
        if !street || w.lanes == 0 || !seen.insert(g.edge_way[e]) || w.has(graph::W_ROUNDABOUT) {
            continue;
        }
        ways += 1;
        let (car, inferred) = ((c.fwd == 0) != (c.bwd == 0), sidewinder_core::crossings::oneway_inferred(w));
        // Lanes both ways in each reading, and whether the 4+ bar sees a difference.
        let wide = |one: bool| u16::from(w.lanes) * if one { 2 } else { 1 } >= 4;
        if car == inferred {
            agree += 1;
        } else if car {
            car_only += 1;
            car_only_wide += usize::from(wide(true) != wide(false));
        } else {
            inferred_only += 1;
            inferred_only_wide += usize::from(wide(true) != wide(false));
        }
    }
    println!(
        "{ways} crossable ways with lanes: {agree} agree; {car_only} one-way by car facts only ({car_only_wide} cross the 4-lane bar), {inferred_only} one-way by inference only ({inferred_only_wide} cross it)"
    );
    Ok(())
}
