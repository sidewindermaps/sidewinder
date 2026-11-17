//! Sidewinder: bike and foot routing on OpenStreetMap.
//!
//!     sidewinder build --pbf data/osm/missouri-latest.osm.pbf --dem data/dem --out data/graphs/missouri.byway
//!     sidewinder route --graph data/graphs/missouri.byway --model gh-calm --from -90.3245,38.6128 --to -90.2555,38.6075
//!     sidewinder bench --graph data/graphs/missouri.byway --model gh-calm --trips ../bench/trips.json --out out.json

use anyhow::Result;
use clap::Parser;
use sidewinder_cli::commands::{self, Command, serve};

#[derive(Parser)]
#[command(name = "sidewinder", about = "Bike and foot routing on OpenStreetMap")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    #[command(flatten)]
    Engine(Command),
    /// Serve Sidewinder's API over HTTP (docs/API.md).
    #[command(display_order = 14)]
    Serve(serve::Args),
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Engine(cmd) => commands::run(cmd),
        Cmd::Serve(args) => serve::run(serve::app(&args)?, &args),
    }
}
