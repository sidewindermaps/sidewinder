//! `sidewinder character`: street-snapped, 1D-network-smoothed street character
//! sidecar (`<graph>.char`, `SWCHAR01`) from an OSM extract and/or custom GeoJSON.

use anyhow::{Result, ensure};
use serde_json::json;
use sidewinder_build::character::{
    ChannelSpec, CharacterBuilder, CharacterPoint, builtin_channel_spec, custom_channel_spec, default_builtin_specs, extract_from_pbf_for_graph,
    parse_from_arg, read_custom_geojson_with_archetypes,
};
use sidewinder_core::graph;
use sidewinder_core::snap::Snapper;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(clap::Args)]
pub struct Args {
    /// Built `.swmap` graph file to compute street character for.
    #[arg(long)]
    pub graph: PathBuf,
    /// Optional OpenStreetMap `.osm.pbf` extract for waterfront and OSM urban fallback channels.
    #[arg(long)]
    pub pbf: Option<PathBuf>,
    /// Optional custom GeoJSON FeatureCollection overlay (`<path>:<channel_name>`). May be repeated.
    #[arg(long = "from", value_name = "PATH:CHANNEL")]
    pub from: Vec<String>,
    /// Output `.char` file path (defaults to `<graph>.char`).
    #[arg(long)]
    pub out: Option<PathBuf>,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph: graph_path,
        pbf,
        from,
        out,
    } = args;
    ensure!(pbf.is_some() || !from.is_empty(), "supply --pbf and/or at least one --from <path>:<channel>");

    // Fail fast: validate all --from specs, total channel limit, and GeoJSON payloads
    // before loading the graph or streaming a potentially multi-gigabyte PBF.
    let parsed_from: Vec<(PathBuf, String)> = from.iter().map(|s| parse_from_arg(s)).collect::<Result<Vec<_>>>()?;

    let mut specs: Vec<ChannelSpec> = if pbf.is_some() { default_builtin_specs() } else { Vec::new() };
    let mut per_channel_archetypes: Vec<HashMap<String, u8>> = vec![HashMap::new(); specs.len()];
    let mut custom_points: Vec<CharacterPoint> = Vec::new();

    for (geo_path, channel_name) in &parsed_from {
        let slot = match specs.iter().position(|s| s.id == *channel_name) {
            Some(existing) => existing,
            None => {
                ensure!(
                    specs.len() < graph::MAX_CHAR_CHANNELS,
                    "too many character channels (limit {})",
                    graph::MAX_CHAR_CHANNELS
                );
                let spec = match graph::builtin_channel_index(channel_name) {
                    Some(b) => builtin_channel_spec(b as usize),
                    None => custom_channel_spec(channel_name.clone()),
                };
                specs.push(spec);
                per_channel_archetypes.push(HashMap::new());
                specs.len() - 1
            }
        };
        let pts = read_custom_geojson_with_archetypes(geo_path, slot as u8, &mut per_channel_archetypes[slot])?;
        eprintln!("loaded {} features from {} into channel {:?}", pts.len(), geo_path.display(), channel_name);
        custom_points.extend(pts);
    }

    let t0 = Instant::now();
    let g = graph::load(&graph_path)?;

    let (points, mut water) = if let Some(ref pbf_path) = pbf {
        let extract = extract_from_pbf_for_graph(pbf_path, &g, true, true)?;
        eprintln!(
            "character extract from {}: {} poi nodes, {} poi ways ({} urban points), {} water polygons, {} water lines, {} rail ways; {:.1?}",
            pbf_path.display(),
            extract.poi_nodes,
            extract.poi_ways,
            extract.urban_points.len(),
            extract.water_polygons,
            extract.water_lines,
            extract.rail_ways,
            t0.elapsed()
        );
        (extract.urban_points, Some(extract.water))
    } else {
        (Vec::new(), None)
    };

    let snapper = Snapper::try_new(&g)?;
    let rail_segs = water.as_ref().map_or(&[][..], |w| w.rail_barriers.as_slice());
    let mut builder = CharacterBuilder::new(&g, &snapper, &specs, rail_segs)?;
    if let Some(ref mut w) = water {
        w.rail_barriers.clear();
        w.rail_barriers.shrink_to_fit();
    }
    builder.snap_batch(&points);
    drop(points);
    builder.snap_batch(&custom_points);
    drop(custom_points);

    let built = builder.finish(water.as_ref())?;
    drop(water);
    drop(snapper);

    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let source = match (pbf.is_some(), !parsed_from.is_empty()) {
        (true, true) => "osm+custom",
        (true, false) => "osm",
        (false, true) => "custom",
        (false, false) => "none",
    };
    let channel_meta: Vec<serde_json::Value> = built
        .stats
        .channels
        .iter()
        .map(|c| {
            json!({
                "activeEdges": c.active_edges,
                "activeKm": (c.active_km * 100.0).round() / 100.0,
                "id": c.id,
                "pointsIn": c.points_in,
                "pointsSnapped": c.points_snapped,
                "pointsStreetMatched": c.points_street_matched,
            })
        })
        .collect();
    let mut meta = json!({
        "activeEdges": built.stats.active_edges,
        "builtAt": graph::iso8601(now_secs),
        "channels": channel_meta,
        "nEdges": built.stats.n_edges,
        "source": source,
    });
    if let Some(pbf_name) = pbf.as_ref().and_then(|p| p.file_name()).map(|f| f.to_string_lossy().to_string()) {
        meta["pbf"] = json!(pbf_name);
    }

    let out_path = out.unwrap_or_else(|| graph::char_path(&graph_path));
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = graph::save_character_for(&out_path, g.graph_id, built.payload(&meta))?;

    let summary: Vec<String> = built
        .stats
        .channels
        .iter()
        .map(|c| format!("{}={} ({:.1} km)", c.id, c.active_edges, c.active_km))
        .collect();
    eprintln!(
        "wrote {} ({:.2} MB): {} active of {} stretches [{}]; {:.1?}; peak memory {:.0} MB",
        out_path.display(),
        bytes as f64 / 1e6,
        built.stats.active_edges,
        built.stats.n_edges,
        summary.join(", "),
        t0.elapsed(),
        sidewinder_core::memory::peak_rss_bytes() as f64 / 1e6
    );
    Ok(())
}
