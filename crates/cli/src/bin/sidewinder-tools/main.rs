//! `sidewinder-tools`: offline diagnostics and measurement utilities (built
//! with `--features tools`).
//!
//!     sidewinder-tools score-lines --graph region.swmap --answers other.json --out scored.json
//!     sidewinder-tools price-line --graph region.swmap --model safer --line line.json

mod api_replay;
mod ban_diff;
mod lanes;
mod potentials;
mod price_line;
mod score_lines;
mod sidewalks;
mod tags;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "sidewinder-tools", version, about = "Offline diagnostics and measurement tools for Sidewinder maps")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Compare bike turn bans by OSM identifiers.
    BanDiff(ban_diff::Args),
    /// Write experimental sidewalk facts for an existing graph, without changing it.
    Sidewalks(sidewalks::Args),
    /// Lay another engine's line onto the graph and price it under a model (debugging).
    #[command(name = "price-line", alias = "trace")]
    Trace(price_line::Args),
    /// The map's bike layer from the graph's own labels, as NDJSON: every way
    /// with bike infrastructure, its label and riding permission each way
    /// along it, and its line (`sidewinder_core::lanes`).
    Lanes(lanes::Args),
    /// Score other engines' answers by Sidewinder's ruler: lay each line onto the
    /// graph and give back GraphHopper's shape with Sidewinder's tags and turns.
    #[command(name = "score-lines", alias = "rescore")]
    Rescore(score_lines::Args),
    /// A way's raw tags from an extract (debugging).
    Tags(tags::Args),
    /// Benchmark the server's routing handler over JSON lines, without a socket.
    #[command(name = "api-replay", alias = "api-bench")]
    ApiBench(api_replay::Args),
    /// Measure node-based potentials from the junction hierarchy on long legs
    /// without writing files beside the map.
    Potentials(potentials::Args),
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::BanDiff(args) => ban_diff::run(args),
        Cmd::Sidewalks(args) => sidewalks::run(args),
        Cmd::Trace(args) => price_line::run(args),
        Cmd::Lanes(args) => lanes::run(args),
        Cmd::Rescore(args) => score_lines::run(args),
        Cmd::Tags(args) => tags::run(args),
        Cmd::ApiBench(args) => api_replay::run(args),
        Cmd::Potentials(args) => potentials::run(args),
    }
}
