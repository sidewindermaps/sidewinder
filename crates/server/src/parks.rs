//! Insert park boundary points and update every coordinate index in the answer.
use crate::shape::{ShapedClass, ShapedCrossing, ShapedInfra, ShapedLiberty, ShapedStep};
use serde_json::{Value, json};
use sidewinder_core::{geo, parks::Parks};

pub(super) struct AnnotateTarget<'a, 'b> {
    pub line: &'b mut Vec<[f64; 2]>,
    pub raw_pts: Option<&'b mut Vec<[f64; 2]>>,
    pub ele: Option<&'b mut Vec<i64>>,
    pub steps: Option<&'b mut [ShapedStep]>,
    pub liberties: Option<&'b mut [ShapedLiberty]>,
    pub classes: Option<&'b mut [ShapedClass<'a>]>,
    pub infra: Option<&'b mut [ShapedInfra<'a>]>,
    pub crossings: Option<&'b mut [ShapedCrossing]>,
    pub explanation_stretches: Option<&'b mut [sidewinder_core::cost::ExplainedStretch]>,
    pub character_highlights: Option<&'b mut [sidewinder_core::summary::CharacterHighlight]>,
    pub raw_at: Option<&'b mut [usize]>,
    pub passes: Option<&'b mut Value>,
    pub pass_places: Option<&'b mut Value>,
}

/// Inserts park boundary points directly into the typed coordinate buffers and
/// remaps every present index array. Works identically for GeoJSON and encoded
/// polyline responses, and when optional arrays (`steps`, `classes`, `infra`,
/// `crossings`) are omitted.
pub(super) fn annotate_typed(target: &mut AnnotateTarget<'_, '_>, maps: &[(&Parks, usize, usize)]) -> Vec<(usize, usize, String)> {
    let mut spans = Vec::new();
    for &(parks, start, end) in maps {
        spans.extend(
            parks
                .spans(&target.line[start..=end])
                .into_iter()
                .map(|(a, b, n)| (a + start as f64, b + start as f64, n)),
        );
    }
    spans.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
    spans.dedup();
    if spans.is_empty() {
        return Vec::new();
    }
    let n = target.line.len();
    let mut positions: Vec<f64> = (0..n).map(|i| i as f64).collect();
    positions.extend(spans.iter().flat_map(|(a, b, _)| [*a, *b]));
    positions.sort_by(f64::total_cmp);
    positions.dedup();
    let at = |x: f64| positions.binary_search_by(|p| p.total_cmp(&x)).unwrap();

    let mut new_line = Vec::with_capacity(positions.len());
    let mut new_raw = target.raw_pts.as_ref().map(|_| Vec::with_capacity(positions.len()));
    let mut new_ele = target.ele.as_ref().map(|_| Vec::with_capacity(positions.len()));
    for &x in &positions {
        let i = x.floor() as usize;
        let t = x - i as f64;
        if t == 0.0 {
            new_line.push(target.line[i]);
            if let (Some(dst), Some(src)) = (&mut new_raw, target.raw_pts.as_deref()) {
                dst.push(src[i]);
            }
            if let (Some(dst), Some(src)) = (&mut new_ele, target.ele.as_deref()) {
                dst.push(src[i]);
            }
            continue;
        }
        let p = geo::interpolate(target.line[i], target.line[i + 1], t);
        // Preserve boundary accuracy to a centimetre, rather than rounding it
        // to either side of a narrow park at the ordinary five decimals.
        let p7 = [(p[0] * 1e7).round() / 1e7, (p[1] * 1e7).round() / 1e7];
        new_line.push(p7);
        if let Some(dst) = &mut new_raw {
            dst.push(p7);
        }
        if let (Some(dst), Some(src)) = (&mut new_ele, target.ele.as_deref()) {
            let z = src[i] as f64 * (1.0 - t) + src[i + 1] as f64 * t;
            dst.push(z.round() as i64);
        }
    }
    *target.line = new_line;
    if let (Some(dst), Some(src)) = (target.raw_pts.as_deref_mut(), new_raw) {
        *dst = src;
    }
    if let (Some(dst), Some(src)) = (target.ele.as_deref_mut(), new_ele) {
        *dst = src;
    }

    if let Some(steps) = target.steps.as_deref_mut() {
        for s in steps {
            s.from = at(s.from as f64);
            s.to = at(s.to as f64);
        }
    }
    if let Some(liberties) = target.liberties.as_deref_mut() {
        for l in liberties {
            l.from = at(l.from as f64);
            l.to = at(l.to as f64);
        }
    }
    if let Some(classes) = target.classes.as_deref_mut() {
        for c in classes {
            c.from = at(c.from as f64);
            c.to = at(c.to as f64);
        }
    }
    if let Some(infra) = target.infra.as_deref_mut() {
        for inf in infra {
            inf.from = at(inf.from as f64);
            inf.to = at(inf.to as f64);
        }
    }
    if let Some(crossings) = target.crossings.as_deref_mut() {
        for c in crossings {
            c.index = at(c.index as f64);
        }
    }
    if let Some(stretches) = target.explanation_stretches.as_deref_mut() {
        for s in stretches {
            s.from = at(s.from as f64);
            s.to = at(s.to as f64);
        }
    }
    if let Some(highlights) = target.character_highlights.as_deref_mut() {
        for h in highlights {
            h.from = at(h.from as f64);
            h.to = at(h.to as f64);
        }
    }
    if let Some(raw_at) = target.raw_at.as_deref_mut() {
        for idx in raw_at {
            *idx = at(*idx as f64);
        }
    }
    // A pass-by point's, where it was passed.
    if let Some(rows) = target.passes.as_deref_mut().and_then(Value::as_array_mut) {
        for row in rows {
            if let Some(i) = row.get("index").and_then(Value::as_u64) {
                row["index"] = json!(at(i as f64));
            }
        }
    }
    // A place passed, where it was passed.
    if let Some(rows) = target
        .pass_places
        .as_deref_mut()
        .and_then(|v| v.get_mut("places"))
        .and_then(Value::as_array_mut)
    {
        for row in rows {
            if let Some(i) = row.get("index").and_then(Value::as_u64) {
                row["index"] = json!(at(i as f64));
            }
        }
    }
    spans.into_iter().map(|(a, b, name)| (at(a), at(b), name)).collect()
}

#[cfg(test)]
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
    // A pass-by point's, where it was passed.
    if let Some(rows) = out.get_mut("passes").and_then(|v| v.as_array_mut()) {
        for row in rows {
            if let Some(i) = row.get("index").and_then(Value::as_u64) {
                row["index"] = json!(at(i as f64));
            }
        }
    }
    // A place passed, where it was passed.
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

    #[test]
    fn typed_boundary_points_remap_every_present_index_and_raw_pts() {
        let parks = Parks::new(vec![sidewinder_core::parks::Park {
            name: "Park".into(),
            outer: vec![[0.002, 0.0], [0.008, 0.0], [0.008, 0.01], [0.002, 0.01], [0.002, 0.0]],
            holes: vec![],
        }]);
        let mut line = vec![[0.0, 0.005], [0.01, 0.005]];
        let mut raw_pts = vec![[0.000001, 0.005001], [0.010002, 0.005002]];
        let mut ele = vec![10_i64, 20];
        let mut steps = vec![crate::shape::ShapedStep {
            distance: 100.0,
            duration: 20,
            street: String::new(),
            road_class: "path",
            traffic: "quiet",
            maneuver: "continue",
            text: "Continue".into(),
            from: 0,
            to: 1,
            ref_: None,
            destination: None,
            exit: None,
            crosses: None,
            ordinal: None,
            landmark: None,
        }];
        let mut classes = vec![ShapedClass {
            from: 0,
            to: 1,
            road_class: "path",
            traffic: "quiet",
            rough: "",
        }];
        let mut infra = vec![ShapedInfra {
            from: 0,
            to: 1,
            kind: "path",
            name: "",
        }];
        let mut crossings = vec![ShapedCrossing {
            index: 1,
            coord: [0.01, 0.005],
            street: "Main".into(),
            light: true,
            kind: "cross",
            class: "primary",
            lanes: Some(4),
            maxspeed: Some(50.0),
            road: None,
            ref_: None,
            ramp: None,
            stop: None,
        }];
        let mut passes = json!([{"index": 1}, {"passed": false}]);
        let mut pass_places = json!({"places": [{"index": 1}]});
        let mut highlights = vec![sidewinder_core::summary::CharacterHighlight {
            from: 0,
            length: 200.0,
            places: None,
            street: "Main".into(),
            themes: vec!["vibrant".into()],
            to: 1,
        }];
        let mut target = AnnotateTarget {
            line: &mut line,
            raw_pts: Some(&mut raw_pts),
            ele: Some(&mut ele),
            steps: Some(&mut steps),
            liberties: None,
            classes: Some(&mut classes),
            infra: Some(&mut infra),
            crossings: Some(&mut crossings),
            explanation_stretches: None,
            character_highlights: Some(&mut highlights),
            raw_at: None,
            passes: Some(&mut passes),
            pass_places: Some(&mut pass_places),
        };
        let spans = annotate_typed(&mut target, &[(&parks, 0, 1)]);
        assert_eq!(spans, vec![(1, 2, "Park".into())]);
        assert_eq!(line, vec![[0.0, 0.005], [0.002, 0.005], [0.008, 0.005], [0.01, 0.005]]);
        assert_eq!(raw_pts[0], [0.000001, 0.005001]);
        assert_eq!(raw_pts[3], [0.010002, 0.005002]);
        assert_eq!(ele, vec![10, 12, 18, 20]);
        assert_eq!((steps[0].from, steps[0].to), (0, 3));
        assert_eq!((classes[0].from, classes[0].to), (0, 3));
        assert_eq!((infra[0].from, infra[0].to), (0, 3));
        assert_eq!(crossings[0].index, 3);
        assert_eq!((highlights[0].from, highlights[0].to), (0, 3));
        assert_eq!(passes[0]["index"], 3);
        assert!(passes[1].get("index").is_none());
        assert_eq!(pass_places["places"][0]["index"], 3);
    }
}

#[cfg(test)]
#[test]
#[ignore = "offline measurement; set PARK_GRAPH and PARK_GEOJSON"]
fn long_route_cost() {
    use sidewinder_core::graph;
    use std::{hint::black_box, time::Instant};
    let path = std::path::PathBuf::from(std::env::var("PARK_GRAPH").unwrap());
    let areas = sidewinder_build::map_areas::Areas::read(std::path::Path::new(&std::env::var("PARK_GEOJSON").unwrap())).unwrap();
    let count = areas.named_parks.len();
    let bytes = serde_json::to_vec(&areas.named_parks).unwrap().len();
    let start = Instant::now();
    let parks = Parks::new(areas.named_parks);
    let load_ms = start.elapsed().as_secs_f64() * 1000.0;
    let g = Box::leak(Box::new(graph::load(&path).unwrap()));
    let map = crate::Map::new(g);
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
