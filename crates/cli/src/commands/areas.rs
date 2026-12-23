//! `sidewinder areas`: each stretch's walk and Explore areas (`<graph>.areas`).
use anyhow::Result;
use serde_json::{Value, json};
use sidewinder_core::graph;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to compute areas for.
    #[arg(long)]
    pub graph: PathBuf,
    /// OpenStreetMap `.osm.pbf` extract the graph was built from.
    #[arg(long)]
    pub pbf: PathBuf,
    /// Optional binary "areas places" file (`SWPLAC04`, docs/FILES.md) supplying
    /// sights and independent vibrant places. Unreadable files are logged and
    /// skipped so areas fall back to the OSM extract alone.
    #[arg(long)]
    pub places: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<()> {
    let Args { graph, pbf, places } = args;
    let t = Instant::now();
    let g = graph::load(&graph)?;
    // Never a reason to fail the map: without usable places, the
    // areas are the extract's alone.
    let (places, places_meta) = match &places {
        None => (None, Value::Null),
        Some(path) => match sidewinder_build::map_areas::PlacesAreas::read(path) {
            Ok(p) => {
                let meta = p.meta.clone();
                (Some(p), meta)
            }
            Err(e) => {
                eprintln!("areas places {} left out ({e:#}); vibrant blocks from the extract, no sights", path.display());
                (None, json!({"error": format!("{e:#}")}))
            }
        },
    };
    let (areas, read) = sidewinder_build::map_areas::Areas::from_extract(&pbf, places.as_ref())?;
    eprintln!(
        "areas read from {}: {} nodes, {} ways, {} relations; {} areas from ways, {} from relations; none from {} (crossing {}, open {}, empty {}), {} relations missing a member; {:.1?}",
        pbf.display(),
        read.nodes,
        read.ways,
        read.relations,
        read.way_areas,
        read.relation_areas,
        read.invalid.iter().sum::<usize>(),
        read.invalid[0],
        read.invalid[1],
        read.invalid[2],
        read.incomplete,
        t.elapsed()
    );
    let flags = sidewinder_build::map_areas::flags(&g, &areas);
    let names = sidewinder_build::map_areas::path_names(&g);
    let vibrance = sidewinder_build::map_areas::vibrance(&g, &areas);
    let count = |f: u8| flags.iter().filter(|&&x| x & f != 0).count();
    let meta = json!({
        "source": pbf.file_name().map(|f| f.to_string_lossy().to_string()),
        "parks": areas.parks,
        "places": areas.places,
        "vibrant_cells": areas.vibrant_cells(),
        "explore_vibrant_from": areas.vibrant_from,
        "explore_vibrant_places": areas.vibrant_places,
        "explore_vibrant_cells": areas.vibrant_explore_cells(),
        "sights": areas.sights.len(),
        "areas_places": places_meta,
        // Vibrance counts per stretch; layers grade them by `min`.
        "vibrance": {
            "from": areas.vibrant_from,
            "min": areas.vibrance_min,
            "codeScale": graph::VIBRANCE_CODE_SCALE,
            "stretches": vibrance.iter().filter(|&&v| v > 0).count(),
        },
    });
    graph::save_areas_with_vibrance(&graph, &flags, &names, &meta, &areas.named_parks, &areas.sights, &vibrance)?;
    eprintln!(
        "{} parks, {} places ({} vibrant cells); Explore's vibrant blocks from {} ({} places, {} cells), {} sights; stretches busy {}, in parks {}, vibrant {}, vibrant for Explore {}, passing a sight {}, of {}; {} unnamed paths named; {:.1?}; peak memory {:.0} MB",
        areas.parks,
        areas.places,
        areas.vibrant_cells(),
        areas.vibrant_from,
        areas.vibrant_places,
        areas.vibrant_explore_cells(),
        areas.sights.len(),
        count(graph::AREA_BUSY),
        count(graph::AREA_PARK),
        count(graph::AREA_VIBRANT),
        count(graph::AREA_VIBRANT_EXPLORE),
        count(graph::AREA_SIGHT),
        flags.len(),
        names.len(),
        t.elapsed(),
        sidewinder_core::memory::peak_rss_bytes() as f64 / 1e6
    );

    Ok(())
}
