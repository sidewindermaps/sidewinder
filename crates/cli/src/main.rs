//! Sidewinder: bike, walk, transit, and car routing on OpenStreetMap.
//!
//!     sidewinder build --pbf region.osm.pbf --dem dem --out region.swmap
//!     sidewinder route --graph region.swmap --mode bike --profile safer --from -90.2432,38.6036 --to -90.2600,38.6080
//!     sidewinder serve --graph region.swmap --port 8780

use anyhow::Result;
use clap::Parser;
use sidewinder_cli::commands::{self, Command, serve};

#[derive(Parser)]
#[command(
    name = "sidewinder",
    version,
    about = "Bike, walk, transit, and car routing on OpenStreetMap",
    after_help = "Source: https://github.com/sidewindermaps/sidewinder\nLicense: AGPL-3.0-only — Copyright (c) 2026 Sidewinder Maps LLC"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    #[command(flatten)]
    Engine(Command),
    /// Serve Sidewinder's HTTP routing and transit API (docs/API.md).
    #[command(display_order = 8)]
    Serve(serve::Args),
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Engine(cmd) => commands::run(cmd),
        Cmd::Serve(args) => serve::run(serve::app(&args)?, &args),
    }
}
