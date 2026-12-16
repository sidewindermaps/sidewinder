//! A region's own area: cells touched by its polygon boundary or containing
//! an interior centre. Hole boundaries count; cells wholly in a hole do not.

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sidewinder_core::coverage::{Row, merge};
use std::path::Path;

type Point = [f64; 2];

pub fn read(path: &Path) -> Result<Vec<Row>> {
    let value = serde_json::from_slice(&std::fs::read(path).with_context(|| format!("reading {}", path.display()))?)?;
    cells(&value).with_context(|| format!("area {}", path.display()))
}

pub fn cells(value: &Value) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    geometry(value, &mut rows)?;
    // Polygon rasterization uses continuous longitude cells, which can run
    // past the date line. Store their periodic, canonical longitude ranges.
    let mut wrapped = Vec::new();
    for [y, from, to] in rows {
        let cell = |x: i32| (x + 1800).rem_euclid(3600) - 1800;
        let (a, b) = (cell(from), cell(to));
        if to - from >= 3599 {
            wrapped.push([y, -1800, 1799]);
        } else if a <= b {
            wrapped.push([y, a, b]);
        } else {
            wrapped.extend([[y, a, 1799], [y, -1800, b]]);
        }
    }
    Ok(merge(wrapped))
}

fn geometry(v: &Value, rows: &mut Vec<Row>) -> Result<()> {
    match v["type"].as_str().context("missing GeoJSON type")? {
        "Feature" => geometry(&v["geometry"], rows),
        "FeatureCollection" => {
            for feature in v["features"].as_array().context("missing features")? {
                geometry(feature, rows)?;
            }
            Ok(())
        }
        "Polygon" => polygon(&v["coordinates"], rows),
        "MultiPolygon" => {
            for p in v["coordinates"].as_array().context("missing polygons")? {
                polygon(p, rows)?;
            }
            Ok(())
        }
        kind => bail!("expected Polygon or MultiPolygon, got {kind}"),
    }
}

fn polygon(v: &Value, rows: &mut Vec<Row>) -> Result<()> {
    let mut rings: Vec<Vec<Point>> = v
        .as_array()
        .context("missing rings")?
        .iter()
        .map(|r| {
            let ring: Vec<Point> = r
                .as_array()
                .context("missing ring points")?
                .iter()
                .map(|p| {
                    let xy = p.as_array().context("expected a position")?;
                    ensure!(xy.len() >= 2, "expected longitude and latitude");
                    let x = xy[0].as_f64().context("invalid longitude")?;
                    let y = xy[1].as_f64().context("invalid latitude")?;
                    ensure!((-180.0..=180.0).contains(&x) && (-90.0..=90.0).contains(&y), "position out of range");
                    // Decimal 0.1° boundaries remain integral, including negatives.
                    Ok([x * 10.0, y * 10.0])
                })
                .collect::<Result<_>>()?;
            ensure!(ring.len() >= 4 && ring.first() == ring.last(), "a ring must have four positions and be closed");
            Ok(ring)
        })
        .collect::<Result<_>>()?;
    ensure!(!rings.is_empty(), "a polygon needs an exterior ring");
    let origin = rings[0][0][0] / 10.0;
    for p in rings.iter_mut().flatten() {
        // Keep ordinary decimal cell boundaries unchanged.
        let d = p[0] / 10.0 - origin;
        if d > 180.0 || d <= -180.0 {
            p[0] = sidewinder_core::geo::unwrap_longitude(origin, p[0] / 10.0) * 10.0;
        }
    }
    // Every boundary cell, including both sides of an edge on a grid line
    // and all four cells at a corner. Clip to each closed vertical cell slab.
    let lower = |v: f64| v.ceil() as i32 - 1;
    for ring in &rings {
        for w in ring.windows(2) {
            let (a, b) = (w[0], w[1]);
            for x in lower(a[0].min(b[0]))..=a[0].max(b[0]).floor() as i32 {
                let (lo, hi) = if a[0] == b[0] {
                    (0.0, 1.0)
                } else {
                    let t0 = (f64::from(x) - a[0]) / (b[0] - a[0]);
                    let t1 = (f64::from(x + 1) - a[0]) / (b[0] - a[0]);
                    (t0.min(t1).max(0.0), t0.max(t1).min(1.0))
                };
                if lo > hi {
                    continue;
                }
                let y0 = a[1] + lo * (b[1] - a[1]);
                let y1 = a[1] + hi * (b[1] - a[1]);
                for y in lower(y0.min(y1))..=y0.max(y1).floor() as i32 {
                    rows.push([y, x, x]);
                }
            }
        }
    }
    // Scanline parity includes exterior interiors and excludes holes without
    // depending on ring winding. Fill centres between successive intersections.
    let south = rings
        .iter()
        .flatten()
        .map(|p| p[1].floor() as i32)
        .min()
        .expect("validated polygon exterior ring has at least 4 points");
    let north = rings
        .iter()
        .flatten()
        .map(|p| p[1].floor() as i32)
        .max()
        .expect("validated polygon exterior ring has at least 4 points");
    let mut crossings = Vec::new();
    for y in south..=north {
        let cy = f64::from(y) + 0.5;
        crossings.clear();
        for ring in &rings {
            for w in ring.windows(2) {
                let (a, b) = (w[0], w[1]);
                if (a[1] > cy) != (b[1] > cy) {
                    crossings.push(a[0] + (cy - a[1]) * (b[0] - a[0]) / (b[1] - a[1]));
                }
            }
        }
        crossings.sort_unstable_by(f64::total_cmp);
        for pair in crossings.as_chunks::<2>().0 {
            let from = (pair[0] - 0.5).ceil() as i32;
            let to = (pair[1] - 0.5).floor() as i32;
            if from <= to {
                rows.push([y, from, to]);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn has(rows: &[Row], x: i32, y: i32) -> bool {
        rows.iter().any(|r| r[0] == y && (r[1]..=r[2]).contains(&x))
    }

    #[test]
    fn seam_polygon_and_hole_cover_local_cells_both_sides() {
        let rows = cells(&json!({"type":"Polygon", "coordinates":[
            [[179.6,-0.4],[-179.6,-0.4],[-179.6,0.4],[179.6,0.4],[179.6,-0.4]],
            [[179.8,-0.2],[-179.8,-0.2],[-179.8,0.2],[179.8,0.2],[179.8,-0.2]]
        ]}))
        .unwrap();
        assert!(has(&rows, 1797, 0));
        assert!(has(&rows, -1798, 0));
        assert!(!has(&rows, 1799, 0), "hole on the east side");
        assert!(!has(&rows, -1800, 0), "hole on the west side");
        assert!(!has(&rows, 0, 0), "not a polygon across Greenwich");
        assert!(rows.iter().all(|r| r[1] >= -1800 && r[2] < 1800));
    }

    #[test]
    fn hole_boundary_counts_but_hole_interior_does_not() {
        let rows = cells(&json!({"type":"Polygon", "coordinates":[
            [[-0.1,-0.1],[1.1,-0.1],[1.1,1.1],[-0.1,1.1],[-0.1,-0.1]],
            [[0.2,0.2],[0.2,0.8],[0.8,0.8],[0.8,0.2],[0.2,0.2]]
        ]}))
        .unwrap();
        for (x, y) in [(-2, 0), (-1, 0), (0, 0), (2, 4), (1, 4), (7, 4), (8, 4), (11, 0)] {
            assert!(has(&rows, x, y), "{x},{y}");
        }
        assert!(!has(&rows, 4, 4));
        assert!(!has(&rows, -3, 0));
        assert!(!has(&rows, 12, 0));
    }

    #[test]
    fn narrow_diagonal_covers_edges_without_filling_its_box() {
        let rows = cells(&json!({"type":"Polygon", "coordinates":[[[0.01,0.01],[0.99,0.99],[0.98,0.99],[0.01,0.01]]]})).unwrap();
        for i in 0..10 {
            assert!(has(&rows, i, i));
        }
        assert!(!has(&rows, 0, 9));
        assert!(!has(&rows, 9, 0));
    }

    #[test]
    fn multipolygons_features_and_invalid_input() {
        let p = json!({"type":"Polygon","coordinates":[[[0.01,0.01],[0.09,0.01],[0.09,0.09],[0.01,0.01]]]});
        assert_eq!(cells(&p).unwrap(), [[0, 0, 0]]);
        let m = json!({"type":"MultiPolygon","coordinates":[p["coordinates"],p["coordinates"]]});
        let f = json!({"type":"FeatureCollection","features":[{"type":"Feature","geometry":m}]});
        assert_eq!(cells(&f).unwrap(), [[0, 0, 0]]);
        for bad in [
            json!({"type":"Point"}),
            json!({"type":"Polygon","coordinates":[]}),
            json!({"type":"Polygon","coordinates":[[[0,0],[1,1]]]}),
        ] {
            assert!(cells(&bad).is_err());
        }
    }
}
