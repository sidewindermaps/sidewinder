//! `sidewinder build`: a graph from an extract and elevation tiles.
use crate::peak_rss_mb;
use anyhow::{Context, Result};
use serde_json::json;
use sidewinder_build::dem;
use sidewinder_build::osm;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    /// Write an experimental .sides sidecar after the ordinary build.
    #[arg(long)]
    sidewalks: bool,
    #[arg(long)]
    pbf: PathBuf,
    #[arg(long)]
    dem: Option<PathBuf>,
    /// Region ID recorded in map metadata.
    #[arg(long)]
    region: Option<String>,
    /// GeoJSON Polygon or MultiPolygon for the region's own area.
    #[arg(long)]
    area: Option<PathBuf>,
    /// GeoJSON polygons the map's coverage is kept to (repeat it: a
    /// region's own area and each of its bands). Without it, every cell
    /// with a junction counts.
    #[arg(long)]
    within: Vec<PathBuf>,
    /// Optional TSV file (CODE\tKIND\tSPEED) overriding built-in statutory national default speeds.
    #[arg(long)]
    default_speeds: Option<PathBuf>,
    #[arg(long)]
    out: PathBuf,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        sidewalks,
        pbf,
        dem,
        region,
        area,
        within,
        default_speeds,
        out,
    } = args;
    if let Some(path) = &default_speeds {
        let n = sidewinder_build::tags::load_default_speeds(path)?;
        eprintln!("default speeds: loaded {n} entries from {}", path.display());
    }
    let t0 = Instant::now();
    let area = area.as_deref().map(sidewinder_build::region_area::read).transpose()?.unwrap_or_default();
    let mut kept = Vec::new();
    for file in &within {
        kept.extend(sidewinder_build::region_area::read(file)?);
    }
    let within = sidewinder_core::coverage::merge(kept);
    // The ways wait beside the graph while it's built.
    let dir = match out.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&dir)?;
    // SIDEWINDER_BUILT_AT pins the build time, so two builds of the same
    // extract can be compared byte for byte.
    let built_at = match sidewinder_core::env::var("BUILT_AT") {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .with_context(|| format!("SIDEWINDER_BUILT_AT={v}: expected seconds since 1970"))?,
        Err(_) => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    let access_date = sidewinder_build::conditional::Date::from_unix(built_at)?;
    let ex = osm::Extract::read_on(&pbf, &dir, access_date)?;
    let t_read = t0.elapsed();
    eprintln!(
        "read {}: {} ways, {} a bike or a walker can use, {} nodes, {} restrictions in {:.1?}",
        pbf.display(),
        ex.ways_read,
        ex.ways.len(),
        ex.nodes(),
        ex.restrictions.len(),
        t_read
    );
    let c = &ex.countries;
    let most: Vec<String> = c
        .ways
        .iter()
        .take(6)
        .map(|(id, n)| format!("{} {n}", if id.is_empty() { "none" } else { id }))
        .collect();
    eprintln!(
        "countries: {} (ways); country rules: {} ways read again from {} blobs; {:.1} s",
        most.join(", "),
        c.reread,
        c.blobs,
        c.secs
    );
    let dem = match dem {
        Some(d) => Some(dem::Dem::load_dir(&d)?.cleaned()),
        None => None,
    };
    if let Some(d) = &dem {
        eprintln!("elevation: {} tiles, read as they're needed", d.tile_count());
    }
    let t2 = Instant::now();
    let mut meta = json!({
        "source": pbf.file_name().map(|f| f.to_string_lossy().to_string()),
        "built_at_unix": built_at,
        "access_date": access_date.to_string(),
        "countries": sidewinder_build::countries::SOURCE,
        "elevation": match &dem {
            None => "none",
            Some(d) if d.has_glo90() => "Copernicus GLO-30 in towns and cities, GLO-90 elsewhere, lowered toward the ground (3x3 minimum, then mean)",
            Some(_) => "Copernicus GLO-30, lowered toward the ground (3x3 minimum, then mean)",
        },
    });
    if let Some(region) = region {
        meta["region"] = json!(region);
    }
    let (g, stats) = sidewinder_build::build::build_file_with_area(ex, dem.as_ref(), meta, &area, &within, &out)?;
    if sidewalks {
        sidewinder_build::sides::write(&g, &pbf, &PathBuf::from(format!("{}.sides", out.display())))?;
    }
    let t_build = t2.elapsed();
    let bytes = std::fs::metadata(&out)?.len();
    eprintln!(
        "graph: {} junctions, {} stretches, {} line points, {} ways kept of {} ({} nodes used); restrictions: {} used, {} skipped ({} except bicycle, {} unknown kind, {} no junction, {} missing way, {} naming a closed way, {} not at via, {} not split at via), {} banned turns; built in {:.1?}; {:.1} MB on disk; total {:.1?}; peak memory {:.0} MB",
        g.n_nodes(),
        g.n_edges(),
        g.geom.len(),
        stats.ways_kept,
        stats.ways_read,
        stats.nodes_used,
        stats.restrictions.used,
        stats.restrictions.skipped(),
        stats.restrictions.except_bicycle,
        stats.restrictions.unknown_kind,
        stats.restrictions.no_junction,
        stats.restrictions.missing_way,
        stats.restrictions.not_bike,
        stats.restrictions.not_at_via,
        stats.restrictions.not_split,
        g.turn_bans.len(),
        t_build,
        bytes as f64 / 1e6,
        t0.elapsed(),
        peak_rss_mb()
    );
    let v = &stats.restrictions.via;
    eprintln!(
        "via-way restrictions: {} used, {} skipped ({} except bicycle, {} unknown or conditional kind, {} malformed, {} missing way, {} not bike, {} disconnected, {} ambiguous); {} extra directions, {} turn entries",
        v.used,
        v.skipped(),
        v.except_bicycle,
        v.unknown_kind,
        v.malformed,
        v.missing_way,
        v.not_bike,
        v.disconnected,
        v.ambiguous,
        g.via_states.len(),
        g.via_turns.len()
    );

    Ok(())
}
