//! The map's occupied 0.1° cells, as sorted [y, first x, last x] runs.
//! Built once with the map; older files can still work them out from junctions.

use crate::graph::Graph;
use serde_json::{Value, json};
use std::borrow::Cow;

pub const CELL_DEG: f64 = 0.1;
pub const CELL_E7: i32 = 1_000_000;
pub type Row = [i32; 3];

/// Merge cells or runs into the canonical order used by /v1/health.
pub fn merge(mut rows: Vec<Row>) -> Vec<Row> {
    rows.sort_unstable();
    let mut out: Vec<Row> = Vec::new();
    for [y, from, to] in rows {
        if let Some(last) = out.last_mut()
            && last[0] == y
            && i64::from(from) <= i64::from(last[2]) + 1
        {
            last[2] = last[2].max(to);
        } else {
            out.push([y, from, to]);
        }
    }
    out
}

/// The cells of `rows` that are also in `within`, both in canonical order
/// (`merge`). A region keeps only the coverage inside its own area and bands:
/// a ferry's far end, reached by a complete way, isn't map there.
pub fn clip(rows: &[Row], within: &[Row]) -> Vec<Row> {
    let mut out = Vec::new();
    let mut j = 0;
    for &[y, from, to] in rows {
        while j < within.len() && within[j][0] < y {
            j += 1;
        }
        let mut k = j;
        while k < within.len() && within[k][0] == y {
            let (a, b) = (from.max(within[k][1]), to.min(within[k][2]));
            if a <= b {
                out.push([y, a, b]);
            }
            k += 1;
        }
    }
    merge(out)
}

/// The bounds of `bbox` (OSM units) that fall within the cells of `rows`.
pub fn clip_bbox(bbox: [i32; 4], rows: &[Row]) -> [i32; 4] {
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return bbox;
    };
    let (x0, x1) = rows.iter().fold((i32::MAX, i32::MIN), |(a, b), r| (a.min(r[1]), b.max(r[2])));
    [
        bbox[0].max(x0 * CELL_E7),
        bbox[1].max(first[0] * CELL_E7),
        bbox[2].min((x1 + 1) * CELL_E7 - 1),
        bbox[3].min((last[0] + 1) * CELL_E7 - 1),
    ]
}

/// Bounds in OSM units, and cells holding junctions. A bounded bit grid keeps
/// workspace independent of the number of junctions (the planet is 0.8 MB).
pub fn cells(coords: &[[i32; 2]]) -> ([i32; 4], Vec<Row>) {
    cells_of(coords, CELL_E7)
}

/// As `cells`, on a grid `side` OSM units (10⁻⁷ degrees) on a side.
fn cells_of(coords: &[[i32; 2]], side: i32) -> ([i32; 4], Vec<Row>) {
    let mut bbox = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
    for c in coords {
        bbox = [bbox[0].min(c[0]), bbox[1].min(c[1]), bbox[2].max(c[0]), bbox[3].max(c[1])];
    }
    if coords.is_empty() {
        return ([0; 4], Vec::new());
    }
    let [west, south, east, north] = bbox.map(|v| v.div_euclid(side));
    let width = (east - west + 1) as usize;
    let height = (north - south + 1) as usize;
    let mut bits = vec![0u64; (width * height).div_ceil(64)];
    for c in coords {
        let i = (c[1].div_euclid(side) - south) as usize * width + (c[0].div_euclid(side) - west) as usize;
        bits[i / 64] |= 1 << (i % 64);
    }
    let has = |x: usize, y: usize| {
        let i = y * width + x;
        bits[i / 64] & (1u64 << (i % 64)) != 0
    };
    let mut rows = Vec::new();
    for y in 0..height {
        let mut x = 0;
        while x < width {
            if !has(x, y) {
                x += 1;
                continue;
            }
            let first = x;
            while x < width && has(x, y) {
                x += 1;
            }
            rows.push([south + y as i32, west + first as i32, west + x as i32 - 1]);
        }
    }
    (bbox, rows)
}

/// A junction counts for coverage and elevation density when a rider can use an arm.
pub fn rider_junction(g: &Graph, v: u32) -> bool {
    g.out_arcs(v).iter().any(|&a| {
        let w = g.way_hot_of(a);
        w.has(crate::graph::W_BIKE | crate::graph::W_FOOT) || w.has3(crate::graph::W3_PRIVATE)
    })
}

/// Build-time coverage. Runtime fallback for older maps deliberately stays unchanged.
pub fn rider_cells(g: &Graph) -> ([i32; 4], Vec<Row>) {
    let coords: Vec<_> = g
        .node_coord
        .iter()
        .enumerate()
        .filter(|(v, _)| rider_junction(g, *v as u32))
        .map(|(_, &c)| c)
        .collect();
    cells(&coords)
}

/// Every square with line points. Marked maps count only rider junctions for
/// GLO-30; unmarked maps retain their original all-junction density.
pub fn elevation_cells(g: &Graph) -> std::collections::BTreeMap<(i32, i32), u64> {
    let mut cells = std::collections::BTreeMap::new();
    for (v, c) in g.node_coord.iter().enumerate() {
        if !g.car_roads || rider_junction(g, v as u32) {
            *cells.entry((c[1].div_euclid(10_000_000), c[0].div_euclid(10_000_000))).or_insert(0) += 1;
        }
    }
    for c in g.geom {
        cells.entry((c[1].div_euclid(10_000_000), c[0].div_euclid(10_000_000))).or_insert(0);
    }
    cells
}

pub struct Coverage {
    /// Degrees on a cell's side: CELL_DEG for maps.
    cell: f64,
    bbox: [i32; 4],
    rows: Cow<'static, [Row]>,
}

impl Coverage {
    /// Scan junctions, including for maps written before the optional sections.
    pub fn new(g: &Graph) -> Self {
        Self::of(g, CELL_DEG)
    }

    /// The cells, `cell` degrees on a side, that hold a junction of `g`.
    pub fn of(g: &Graph, cell: f64) -> Self {
        let (bbox, rows) = cells_of(g.node_coord, (cell * 1e7).round() as i32);
        Self {
            cell,
            bbox,
            rows: Cow::Owned(rows),
        }
    }

    /// From cells or runs `[y, x from, x to]`, `cell` degrees on a side: a
    /// region's own area, for one.
    pub fn from_rows(cell: f64, rows: &[Row]) -> Self {
        let rows = merge(rows.iter().map(|r| [r[0], r[1].min(r[2]), r[1].max(r[2])]).collect());
        let e7 = |v: i32| (f64::from(v) * cell * 1e7).round() as i32;
        let bbox = match (rows.iter().map(|r| r[1]).min(), rows.iter().map(|r| r[2]).max()) {
            (Some(west), Some(east)) => [
                e7(west),
                e7(rows[0][0]),
                e7(east.saturating_add(1)),
                e7(rows[rows.len() - 1][0].saturating_add(1)),
            ],
            _ => [0; 4],
        };
        Self {
            cell,
            bbox,
            rows: Cow::Owned(rows),
        }
    }

    /// From `{cell, rows}`, as `to_json` writes it; None if it isn't that.
    pub fn from_json(v: &Value) -> Option<Self> {
        let cell = v["cell"].as_f64().filter(|c| *c > 0.0)?;
        let rows: Vec<Row> = serde_json::from_value(v["rows"].clone()).ok()?;
        Some(Self::from_rows(cell, &rows))
    }

    pub fn from_graph(g: &Graph) -> Self {
        match g.coverage_bbox {
            &[bbox] => Self {
                cell: CELL_DEG,
                bbox,
                rows: Cow::Borrowed(g.coverage),
            },
            _ => Self::new(g),
        }
    }

    pub fn contains(&self, p: [f64; 2]) -> bool {
        let [x, y] = p.map(|v| (v / self.cell).floor() as i32);
        let i = self.rows.partition_point(|r| r[0] < y || (r[0] == y && r[2] < x));
        self.rows.get(i).is_some_and(|r| r[0] == y && r[1] <= x)
    }

    pub fn cell(&self) -> f64 {
        self.cell
    }

    pub fn bbox(&self) -> [f64; 4] {
        self.bbox.map(|v| f64::from(v) / 1e7)
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn to_json(&self) -> Value {
        json!({"bbox": self.bbox(), "cell": self.cell, "rows": self.rows})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cells_keep_negative_boundaries_gaps_and_exact_bounds() {
        let (bbox, rows) = cells(&[[-1, -1], [-1_000_000, -1_000_000], [0, 0], [999_999, 1], [2_000_000, 0]]);
        assert_eq!(bbox, [-1_000_000, -1_000_000, 2_000_000, 1]);
        assert_eq!(rows, [[-1, -1, -1], [0, 0, 0], [0, 2, 2]]);
        assert_eq!(cells(&[]), ([0; 4], vec![]));
        let coverage = Coverage::from_rows(CELL_DEG, &rows);
        assert_eq!(coverage.rows, Cow::<[Row]>::Owned(rows.clone()));
        let coverage = Coverage {
            cell: CELL_DEG,
            bbox,
            rows: Cow::Owned(rows),
        };
        assert!(coverage.contains([-0.1, -0.1]));
        assert!(coverage.contains([0.099, 0.099]));
        assert!(!coverage.contains([0.1, 0.0]));
        assert!(!coverage.contains([0.0, -0.001]));
        assert!(!coverage.contains([180.0, 90.0]));
    }

    #[test]
    fn clipping_keeps_only_cells_in_both() {
        let rows = [[-1, -5, 5], [0, 0, 9], [3, 7, 7], [4, 0, 1]];
        let within = [[-1, -2, -1], [-1, 1, 2], [0, 3, 20], [2, 0, 9], [4, 1, 1]];
        let clipped = clip(&rows, &within);
        assert_eq!(clipped, [[-1, -2, -1], [-1, 1, 2], [0, 3, 9], [4, 1, 1]]);
        assert!(clip(&rows, &[]).is_empty());
        assert_eq!(
            clip_bbox([-5_000_000, -1_000_000, 9_500_000, 4_200_000], &clipped),
            [-2_000_000, -1_000_000, 9_500_000, 4_200_000]
        );
        assert_eq!(
            clip_bbox([0, 0, 50_000_000, 50_000_000], &[[1, 2, 3]]),
            [2_000_000, 1_000_000, 3_999_999, 1_999_999]
        );
    }
}
