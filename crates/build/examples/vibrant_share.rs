//! Explore's vibrant blocks counted from OSM and from a region's places, in a box
//! (#128 stage 3): vibrant cells, and the share of stretch length on vibrant
//! blocks and passing a sight, for the OSM count and each places threshold.
//!
//!   cargo run --release -p sidewinder-build --example vibrant_share -- \
//!     GRAPH PBF AREAS_PLACES WEST,SOUTH,EAST,NORTH [THRESHOLD...]
//!
//! AREAS_PLACES is `sidewinder areas-places`'s file, or `-` for OSM only.
use anyhow::Result;
use sidewinder_build::map_areas::{self, Areas, PlacesAreas};
use sidewinder_core::geo::to_deg;
use sidewinder_core::graph::{self, AREA_SIGHT, AREA_VIBRANT_EXPLORE};
use std::path::Path;

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let g = graph::load(Path::new(&a[0]))?;
    let places = if a[2] == "-" { None } else { Some(PlacesAreas::read(Path::new(&a[2]))?) };
    let b: Vec<f64> = a[3].split(',').map(|v| v.parse().unwrap()).collect();
    let bbox = [b[0], b[1], b[2], b[3]];
    let thresholds: Vec<u32> = a[4..].iter().map(|v| v.parse().unwrap()).collect();
    let dir = std::env::temp_dir().join(format!("vibrant-share-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let lines = map_areas::extract(Path::new(&a[1]), &dir)?;
    let inside: Vec<usize> = (0..g.n_edges())
        .filter(|&e| {
            let p = g.edge_points(e)[0];
            let (x, y) = (to_deg(p[0]), to_deg(p[1]));
            x >= bbox[0] && x <= bbox[2] && y >= bbox[1] && y <= bbox[3]
        })
        .collect();
    let total: f64 = inside.iter().map(|&e| f64::from(g.edge_len[e])).sum();
    let report = |label: String, areas: &Areas| {
        let flags = map_areas::flags(&g, areas);
        let share = |f: u8| inside.iter().filter(|&&e| flags[e] & f != 0).map(|&e| f64::from(g.edge_len[e])).sum::<f64>() * 100.0 / total;
        println!(
            "{label}: {} vibrant places counted, {} vibrant cells in the box; stretch length vibrant {:.2}%, passing a sight {:.2}%",
            areas.vibrant_places,
            areas.vibrant_cells_in(bbox),
            share(AREA_VIBRANT_EXPLORE),
            share(AREA_SIGHT)
        );
        // DUMP=dir: each count's vibrant cells' corners, as JSON.
        if let Ok(dump) = std::env::var("DUMP") {
            let path = Path::new(&dump).join(format!("{}.json", label.replace([' ', '(', ')'], "")));
            std::fs::write(path, serde_json::to_vec(&areas.vibrant_corners()).unwrap()).unwrap();
        }
        // PROBES="name@lon,lat/...": whether each is on a vibrant block.
        if let Ok(probes) = std::env::var("PROBES") {
            for probe in probes.split('/').filter(|p| !p.is_empty()) {
                let (name, at) = probe.split_once('@').unwrap();
                let c: Vec<f64> = at.split(',').map(|v| v.parse().unwrap()).collect();
                println!("  {name}: {}", if areas.is_vibrant_explore([c[0], c[1]]) { "vibrant" } else { "-" });
            }
        }
    };
    report("osm (8)".into(), &Areas::read(&lines)?);
    for t in thresholds {
        report(format!("places ({t})"), &Areas::read_tuned(&lines, places.as_ref(), t)?);
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
