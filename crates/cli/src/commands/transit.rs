//! `sidewinder transit`: build timetables from local GTFS feeds or a feed
//! ledger, re-link one to a new map, or plan trips through the server handler.
use crate::maps::server_app_with;
use crate::peak_rss_mb;
use anyhow::{Context, Result, bail};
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
        #[arg(long)]
        timetable: PathBuf,
        #[arg(long)]
        graph: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a timetable from local GTFS feeds (`--gtfs`) or a feed ledger (`--feeds`), optionally linked to a map.
    Build {
        /// Local GTFS `.zip` archive or directory (repeat for multiple feeds).
        #[arg(long, conflicts_with = "feeds", required_unless_present = "feeds")]
        gtfs: Vec<PathBuf>,
        /// Feed ledger JSON file (alternative to `--gtfs`).
        #[arg(long, conflicts_with = "gtfs", required_unless_present = "gtfs")]
        feeds: Option<PathBuf>,
        /// Directory holding `<id>/gtfs.zip` feeds named by `--feeds`.
        #[arg(long, default_value = "data/transit/feeds")]
        feed_dir: PathBuf,
        /// Region name recorded in timetable metadata (required with `--feeds`; defaults to "local" with `--gtfs`).
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        graph: Option<PathBuf>,
        /// Defaults to <graph>.transit.
        #[arg(long, required_unless_present = "graph")]
        out: Option<PathBuf>,
        /// The build's day (YYYY-MM-DD): the timetable starts the day before.
        /// Today (UTC) by default.
        #[arg(long)]
        date: Option<String>,
        /// Include ledger feeds whose licence isn't recorded as allowing commercial use.
        #[arg(long)]
        all_licences: bool,
    },
    /// Plan one trip through the server's own handler: a /v1/transit body as JSON.
    Plan {
        #[arg(long, required = true)]
        graph: Vec<PathBuf>,
        #[arg(long)]
        body: Option<String>,
        /// Many trips: a file of bodies, one a line; one answer a line.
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
            gtfs,
            feeds,
            feed_dir,
            region,
            graph: gpath,
            out,
            date,
            all_licences,
        } => {
            let t = Instant::now();
            let g = gpath.as_ref().map(|p| graph::load(p)).transpose()?;
            let date = match date {
                Some(d) => chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d")?,
                None => chrono::DateTime::from_timestamp(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64, 0)
                    .context("the clock")?
                    .date_naive(),
            };
            let tables = if !gtfs.is_empty() {
                let region = region.as_deref().unwrap_or("local");
                sidewinder_transit::build::from_gtfs(&gtfs, region, g.as_ref(), date)?
            } else {
                let feeds = feeds.as_ref().context("pass --gtfs or --feeds")?;
                let Some(region) = region.as_deref() else {
                    bail!("--region is required when building from --feeds");
                };
                let ledger = sidewinder_transit::ledger::Ledger::read(feeds)?;
                sidewinder_transit::build::region_optional(&ledger, region, &feed_dir, g.as_ref(), date, all_licences)?
            };
            let out = out.unwrap_or_else(|| serve::transit::path_for(gpath.as_ref().expect("graph or out required")));
            let size = tables.write(&out)?;
            println!(
                "{}: {:.1} MB, {} stops, {} routes, {} trips; built in {:.1} s; peak memory {:.0} MB",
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
