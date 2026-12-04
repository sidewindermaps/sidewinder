//! `sidewinder transit`: build a region's timetable, re-link one to a newer map,
//! or plan transit trips through the server's handler.
use crate::maps::server_app_with;
use crate::peak_rss_mb;
use anyhow::{Context, Result};
use clap::Subcommand;
use serde_json::{Value, json};
use sidewinder_core::graph;
use sidewinder_server as serve;
use std::path::PathBuf;
use std::time::Instant;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: TransitCmd,
}

#[derive(Subcommand)]
pub enum TransitCmd {
    /// Re-link a timetable to a new map, preserving its feed rules and entrances.
    Link {
        /// Existing timetable file to re-link.
        #[arg(long)]
        timetable: PathBuf,
        /// Target built map file.
        #[arg(long)]
        graph: PathBuf,
        /// Output path for the re-linked timetable.
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a region's timetable from GTFS feeds, linked to its map.
    Build {
        /// Feed ledger JSON describing feeds and bike/licence rules (see tests/fixtures/transit/feeds.json).
        #[arg(long)]
        feeds: PathBuf,
        /// Directory containing `<feed_id>/gtfs.zip` archives.
        #[arg(long, default_value = "data/transit/feeds")]
        feed_dir: PathBuf,
        /// Region name to select feeds from the ledger.
        #[arg(long)]
        region: String,
        /// Built map file to link stops against (optional if `--out` is set).
        #[arg(long)]
        graph: Option<PathBuf>,
        /// Output timetable path (defaults to `<graph>.transit`).
        #[arg(long, required_unless_present = "graph")]
        out: Option<PathBuf>,
        /// Build reference date (`YYYY-MM-DD`); timetable window starts the day before. Defaults to today (UTC).
        #[arg(long)]
        date: Option<String>,
        /// Include feeds regardless of recorded licence flags.
        #[arg(long)]
        all_licences: bool,
    },
    /// Plan one or more transit trips through the server handler using `/v1/transit` JSON bodies.
    Plan {
        /// Built map file(s) with adjacent `.transit` timetables; repeatable.
        #[arg(long, required = true)]
        graph: Vec<PathBuf>,
        /// Single `/v1/transit` JSON request body.
        #[arg(long)]
        body: Option<String>,
        /// File of `/v1/transit` JSON request bodies, one per line; prints one JSON response per line.
        #[arg(long)]
        bodies: Option<PathBuf>,
    },
}

pub fn run(args: Args) -> Result<()> {
    let Args { cmd } = args;
    match cmd {
        TransitCmd::Link { timetable, graph: gpath, out } => {
            let tt = sidewinder_transit::tt::Timetable::load(&timetable)?;
            let mut tables = sidewinder_transit::tt::Tables::from_view(&tt);
            let inputs = tables.meta.get("linkInputs").context("timetable has no link inputs; rebuild it")?;
            let rules: Vec<[u32; 4]> = serde_json::from_value(inputs["stopRules"].clone())?;
            let entrances = serde_json::from_value(inputs["entrances"].clone())?;
            let rules = rules
                .into_iter()
                .map(|[a, b, k, m]| Ok(((a, b), (u8::try_from(k)?, m))))
                .collect::<Result<sidewinder_transit::build::StopRules>>()?;
            let g = graph::load(&gpath)?;
            sidewinder_transit::link::link(&mut tables, &g, &rules, &entrances)?;
            tables.view().check()?;
            tables.write(&out)?;
        }
        TransitCmd::Build {
            feeds,
            feed_dir,
            region,
            graph: gpath,
            out,
            date,
            all_licences,
        } => {
            let t = Instant::now();
            let ledger = sidewinder_transit::ledger::Ledger::read(&feeds)?;
            let g = gpath.as_ref().map(|p| graph::load(p)).transpose()?;
            let date = match date {
                Some(d) => chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d")?,
                None => chrono::DateTime::from_timestamp(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64, 0)
                    .context("the clock")?
                    .date_naive(),
            };
            let tables = sidewinder_transit::build::region_optional(&ledger, &region, &feed_dir, g.as_ref(), date, all_licences)?;
            let out = out.unwrap_or_else(|| serve::transit::path_for(gpath.as_ref().expect("graph or out required")));
            let size = tables.write(&out)?;
            println!(
                "{}: {:.1} MB, {} stops, {} routes, {} trips; built and linked in {:.1} s; peak memory {:.0} MB",
                out.display(),
                size as f64 / 1e6,
                tables.stops.len(),
                tables.routes.len(),
                tables.trips.len(),
                t.elapsed().as_secs_f64(),
                peak_rss_mb()
            );
        }
        TransitCmd::Plan { graph: paths, body, bodies } => {
            let app = server_app_with(&paths, true, true, true)?;
            let answer = |text: &str| -> Result<Value> {
                let body: serve::TransitBody = serve::street::read(serde_json::from_str(text)?).map_err(|p| anyhow::anyhow!(p.message))?;
                Ok(match app.transit(&body) {
                    Ok(v) => v,
                    Err(p) => json!({"code": p.code, "message": p.message}),
                })
            };
            if let Some(body) = body {
                println!("{}", serde_json::to_string_pretty(&answer(&body)?)?);
            }
            if let Some(path) = bodies {
                for line in std::fs::read_to_string(path)?.lines().filter(|l| !l.trim().is_empty()) {
                    println!("{}", answer(line)?);
                }
            }
        }
    }
    Ok(())
}
