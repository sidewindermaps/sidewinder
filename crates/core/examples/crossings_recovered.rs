//! Hold rider lines fixed while auditing the car-road bridge selection (#93).
//! Usage: crossings_recovered MAP ANSWERS.json [MORE.json ...]
//! Accepts CLI bench objects or api-replay JSON lines. Counts are occurrences
//! on these routes, plus distinct recovered (coordinate, street) locations.
use anyhow::Result;
use serde_json::{Value, json};
use sidewinder_core::{crossings::Index, graph};
use std::collections::BTreeSet;
fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut g = graph::load(std::path::Path::new(&args.next().expect("MAP")))?;
    anyhow::ensure!(g.car_roads, "requires a marked car-road map");
    let new = Index::new(&g);
    g.car_roads = false;
    let old = Index::new(&g);
    g.car_roads = true;
    for path in args {
        let raw = std::fs::read_to_string(&path)?;
        let values: Vec<Value> = match serde_json::from_str::<Value>(&raw) {
            Ok(v) if v.get("answer").is_some() => vec![v["answer"].clone()],
            Ok(v) if v.get("coords").is_some() => vec![v],
            Ok(v) => v.as_object().expect("bench object").values().cloned().collect(),
            Err(_) => raw
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .map(|v| v.get("answer").cloned().unwrap_or(v))
                .collect(),
        };
        let (mut routes, mut before, mut after, mut recovered, mut lost) = (0, 0, 0, 0, 0);
        let mut unique = BTreeSet::new();
        for v in values {
            let Some(coords) = v["coords"].as_array() else { continue };
            let line: Vec<_> = coords.iter().map(|p| [p[0].as_f64().unwrap(), p[1].as_f64().unwrap()]).collect();
            let a = old.crossings(&g, &line);
            let b = new.crossings(&g, &line);
            routes += 1;
            before += a.len();
            after += b.len();
            for c in b.iter().filter(|c| !a.contains(c)) {
                recovered += 1;
                unique.insert(serde_json::to_string(&json!([c.coord, c.street]))?);
            }
            lost += a.iter().filter(|c| !b.contains(c)).count();
        }
        println!(
            "{}",
            json!({"answers": path, "routes": routes, "before": before, "after": after,
            "recovered": recovered, "lost": lost, "unique_recovered": unique.len(), "locations": unique})
        );
    }
    Ok(())
}
