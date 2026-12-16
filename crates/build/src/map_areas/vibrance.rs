//! Vibrant block detection and smoothed per-stretch vibrance scoring.

use super::{Areas, sample_street};
use rayon::prelude::*;
use sidewinder_core::graph::{self, Graph};
use std::collections::{HashMap, HashSet};

/// The grid places are counted on: about 100 m across in the middle latitudes.
pub(super) const CELL_LNG: f64 = 0.00125;
pub(super) const CELL_LAT: f64 = 0.001;
/// A cell is vibrant when it and the eight around it have this many places.
pub(super) const VIBRANT_MIN: u32 = 8;
/// ...or this many independent places worth a look, counted from the
/// region's places (`PlacesAreas`). Calibrated on St. Louis so the share of
/// vibrant stretches stays at ~5.0%, shifting blocks from chain strips to main streets.
pub const VIBRANT_MIN_PLACES: u32 = 5;

/// Explore's vibrant blocks come from the places only when they find at
/// least this share of the extract's vibrant cells. Below it the region's
/// places are too thin for the graph (few places reach quality 3, or the places
/// cover less than the graph), and Explore keeps the extract's blocks rather than
/// lose most of them.
const PLACES_VIBRANT_MIN_SHARE: f64 = 0.5;

pub(super) fn wrap_cell(x: i64, period: i64) -> i64 {
    (x + period / 2).rem_euclid(period) - period / 2
}

pub(super) fn cell_of(p: [f64; 2]) -> (i64, i64) {
    (
        wrap_cell((p[0] / CELL_LNG).floor() as i64, (360.0 / CELL_LNG) as i64),
        (p[1] / CELL_LAT).floor() as i64,
    )
}

pub(super) fn places_enough(osm_cells: usize, places_cells: usize) -> bool {
    osm_cells == 0 || places_cells as f64 >= PLACES_VIBRANT_MIN_SHARE * osm_cells as f64
}

/// A cell with places of its own is vibrant when its 3x3 neighbourhood has
/// at least `min`: an empty cell beside a busy block isn't vibrant itself.
pub(super) fn vibrant_cells(counts: &HashMap<(i64, i64), u32>, min: u32) -> HashSet<(i64, i64)> {
    counts
        .keys()
        .copied()
        .filter(|&(i, j)| {
            let around: u32 = (i - 1..=i + 1)
                .flat_map(|a| (j - 1..=j + 1).map(move |b| (wrap_cell(a, (360.0 / CELL_LNG) as i64), b)))
                .filter_map(|k| counts.get(&k))
                .sum();
            around >= min
        })
        .collect()
}

/// The 3x3 neighbourhood sums of a cell count: each cell's own count and
/// its eight neighbours', for every cell where it isn't 0.
pub(super) fn neighbourhood_sums(counts: &HashMap<(i64, i64), u32>) -> HashMap<(i64, i64), u32> {
    let period = (360.0 / CELL_LNG) as i64;
    let mut out: HashMap<(i64, i64), u32> = HashMap::with_capacity(counts.len() * 4);
    for (&(i, j), &n) in counts {
        for a in i - 1..=i + 1 {
            for b in j - 1..=j + 1 {
                *out.entry((wrap_cell(a, period), b)).or_default() += n;
            }
        }
    }
    out
}

impl Areas {
    /// On a vibrant block as Explore counts them: the places' count
    /// where the areas were made with it, else the extract's.
    pub fn is_vibrant_explore(&self, p: [f64; 2]) -> bool {
        match &self.vibrant_explore {
            Some(cells) => cells.contains(&cell_of(p)),
            None => self.is_vibrant(p),
        }
    }

    /// Explore's vibrant cells.
    pub fn vibrant_explore_cells(&self) -> usize {
        self.vibrant_explore.as_ref().map_or(self.vibrant.len(), HashSet::len)
    }

    pub fn is_vibrant(&self, p: [f64; 2]) -> bool {
        self.vibrant.contains(&cell_of(p))
    }

    pub fn vibrant_cells(&self) -> usize {
        self.vibrant.len()
    }

    /// The vibrance count at a point: the 3x3 neighbourhood sums of
    /// the vibrant places' count (the one Explore's blocks are counted
    /// from), taken at the cells' centres and blended between the four
    /// nearest, so it changes smoothly along a street rather than in steps
    /// at the cells' edges. At a cell's centre it is the count the yes/no
    /// flag compares with its threshold.
    pub fn vibrance_at(&self, p: [f64; 2]) -> f64 {
        if self.vibrance_sums.is_empty() {
            return 0.0;
        }
        let period = (360.0 / CELL_LNG) as i64;
        let (u, v) = (p[0] / CELL_LNG - 0.5, p[1] / CELL_LAT - 0.5);
        let (i, j) = (u.floor(), v.floor());
        let (fx, fy) = (u - i, v - j);
        let (i, j) = (i as i64, j as i64);
        let at = |a: i64, b: i64| f64::from(self.vibrance_sums.get(&(wrap_cell(a, period), b)).copied().unwrap_or(0));
        at(i, j) * (1.0 - fx) * (1.0 - fy) + at(i + 1, j) * fx * (1.0 - fy) + at(i, j + 1) * (1.0 - fx) * fy + at(i + 1, j + 1) * fx * fy
    }
}

pub(super) fn edge_vibrance(pts: &[[f64; 2]], areas: &Areas) -> u8 {
    let mean = pts.iter().map(|&p| areas.vibrance_at(p)).sum::<f64>() / pts.len() as f64;
    graph::vibrance_code(mean)
}

/// Each stretch's vibrance count, coded (`graph::vibrance_code`): the mean
/// of `Areas::vibrance_at` over its points every SAMPLE_M metres; 0 where
/// there are no vibrant places near.
pub fn vibrance(g: &Graph, areas: &Areas) -> Vec<u8> {
    if areas.vibrance_sums.is_empty() {
        return vec![0; g.n_edges()];
    }
    (0..g.n_edges())
        .into_par_iter()
        .map_init(Vec::new, |pts, e| {
            sample_street(g, e, pts);
            edge_vibrance(pts, areas)
        })
        .collect()
}
