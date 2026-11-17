//! Insert park boundary points and update every coordinate index in the answer.
use serde_json::{Value, json};
use sidewinder_core::{geo, parks::Parks};

pub(super) fn annotate(out: &mut Value, maps: &[(&Parks, usize, usize)]) {
    let coords = out["geometry"]["coordinates"].as_array().unwrap();
    let line: Vec<_> = coords.iter().map(|p| [p[0].as_f64().unwrap(), p[1].as_f64().unwrap()]).collect();
    let mut spans = Vec::new();
    for &(parks, start, end) in maps {
        spans.extend(
            parks
                .spans(&line[start..=end])
                .into_iter()
                .map(|(a, b, n)| (a + start as f64, b + start as f64, n)),
        );
    }
    spans.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
    spans.dedup();
    out["parks"] = json!([]);
    if spans.is_empty() {
        return;
    }
    let coords = out["geometry"]["coordinates"].as_array().unwrap();
    let mut positions: Vec<f64> = (0..coords.len()).map(|i| i as f64).collect();
    positions.extend(spans.iter().flat_map(|(a, b, _)| [*a, *b]));
    positions.sort_by(f64::total_cmp);
    positions.dedup();
    let at = |x: f64| positions.binary_search_by(|p| p.total_cmp(&x)).unwrap();
    let mut new_coords = Vec::new();
    for &x in &positions {
        let i = x.floor() as usize;
        let t = x - i as f64;
        if t == 0.0 {
            new_coords.push(coords[i].clone());
            continue;
        }
        let p = geo::interpolate(line[i], line[i + 1], t);
        let z = coords[i][2].as_f64().unwrap() * (1.0 - t) + coords[i + 1][2].as_f64().unwrap() * t;
        // Preserve boundary accuracy to a centimetre, rather than rounding it
        // to either side of a narrow park at the ordinary five decimals.
        new_coords.push(json!([(p[0] * 1e7).round() / 1e7, (p[1] * 1e7).round() / 1e7, z.round() as i64]));
    }
    for field in ["steps", "liberties"] {
        if let Some(rows) = out.get_mut(field).and_then(|v| v.as_array_mut()) {
            for row in rows {
                for key in ["from", "to"] {
                    row[key] = json!(at(row[key].as_u64().unwrap() as f64));
                }
            }
        }
    }
    for field in ["classes", "infra"] {
        if let Some(rows) = out.get_mut(field).and_then(|v| v.as_array_mut()) {
            for row in rows {
                for key in [0, 1] {
                    row[key] = json!(at(row[key].as_u64().unwrap() as f64));
                }
            }
        }
    }
    if let Some(rows) = out["crossings"].as_array_mut() {
        for row in rows {
            row["index"] = json!(at(row["index"].as_u64().unwrap() as f64));
        }
    }
    // A pass-by point's (#135), where it was passed.
    if let Some(rows) = out.get_mut("passes").and_then(|v| v.as_array_mut()) {
        for row in rows {
            if let Some(i) = row.get("index").and_then(Value::as_u64) {
                row["index"] = json!(at(i as f64));
            }
        }
    }
    // A place passed (#136), where it was passed.
    if let Some(rows) = out.get_mut("passPlaces").and_then(|v| v.get_mut("places")).and_then(|v| v.as_array_mut()) {
        for row in rows {
            if let Some(i) = row.get("index").and_then(Value::as_u64) {
                row["index"] = json!(at(i as f64));
            }
        }
    }
    out["parks"] = json!(spans.iter().map(|(a, b, name)| json!([at(*a), at(*b), name])).collect::<Vec<_>>());
    out["geometry"]["coordinates"] = json!(new_coords);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn boundary_points_remap_every_existing_index() {
        let parks = Parks::new(vec![sidewinder_core::parks::Park {
            name: "Park".into(),
            outer: vec![[0.002, 0.0], [0.008, 0.0], [0.008, 0.01], [0.002, 0.01], [0.002, 0.0]],
            holes: vec![],
        }]);
        let mut answer = json!({"geometry":{"type":"LineString","coordinates":[[0.0,0.005,10],[0.01,0.005,20]]},"steps":[{"from":0,"to":1}],"classes":[[0,1,"path","quiet"]],"infra":[[0,1,"path",""]],"liberties":[{"from":0,"to":1}],"crossings":[{"index":1}],"passes":[{"index":1},{"passed":false}]});
        annotate(&mut answer, &[(&parks, 0, 1)]);
        assert_eq!(answer["parks"], json!([[1, 2, "Park"]]));
        assert_eq!(
            answer["geometry"]["coordinates"],
            json!([[0.0, 0.005, 10], [0.002, 0.005, 12], [0.008, 0.005, 18], [0.01, 0.005, 20]])
        );
        assert_eq!(answer["steps"][0]["to"], 3);
        assert_eq!(answer["liberties"][0]["to"], 3);
        assert_eq!(answer["classes"][0][1], 3);
        assert_eq!(answer["infra"][0][1], 3);
        assert_eq!(answer["crossings"][0]["index"], 3);
        assert_eq!(answer["passes"][0]["index"], 3);
        assert!(answer["passes"][1].get("index").is_none());
    }
}

#[cfg(test)]
#[test]
#[ignore = "offline measurement; set PARK_GRAPH and PARK_GEOJSON"]
fn long_route_cost() {
    use sidewinder_core::{graph, landmarks};
    use std::{hint::black_box, time::Instant};
    let path = std::path::PathBuf::from(std::env::var("PARK_GRAPH").unwrap());
    let areas = sidewinder_build::map_areas::Areas::read(std::path::Path::new(&std::env::var("PARK_GEOJSON").unwrap())).unwrap();
    let count = areas.named_parks.len();
    let bytes = serde_json::to_vec(&areas.named_parks).unwrap().len();
    let start = Instant::now();
    let parks = Parks::new(areas.named_parks);
    let load_ms = start.elapsed().as_secs_f64() * 1000.0;
    let g = Box::leak(Box::new(graph::load(&path).unwrap()));
    let mut map = crate::Map::new(g);
    if let Ok(loaded) = landmarks::load_all(&landmarks::path_for(&path), g) {
        map = map.with_landmarks(loaded.sets).with_tiles(loaded.tiles);
    }
    let app = crate::App::of(map);
    let body = serde_json::from_value(json!({"waypoints":[[-90.19,38.627],[-91.4368,38.7042]],"profile":"bike","vibe":"direct"})).unwrap();
    let answer = app.route(&body).unwrap();
    let n = answer["coords"].as_array().unwrap().len();
    let mut named = answer.clone();
    annotate(&mut named, &[(&parks, 0, n - 1)]);
    let mut times = [Vec::new(), Vec::new()];
    for _ in 0..101 {
        for (mode, samples) in times.iter_mut().enumerate() {
            let start = Instant::now();
            let mut out = answer.clone();
            if mode == 1 {
                annotate(&mut out, &[(&parks, 0, n - 1)]);
            }
            black_box(serde_json::to_vec(&out).unwrap());
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    for samples in &mut times {
        samples.sort_by(f64::total_cmp);
    }
    eprintln!(
        "parks={count} section_bytes={bytes} index_load_ms={load_ms:.3} route_m={} coords_before={n} coords_after={} spans={} before_median_ms={:.3} after_median_ms={:.3} before_p95_ms={:.3} after_p95_ms={:.3}",
        answer["distance"],
        named["coords"].as_array().unwrap().len(),
        named["parks"].as_array().unwrap().len(),
        times[0][50],
        times[1][50],
        times[0][95],
        times[1][95]
    );
}
