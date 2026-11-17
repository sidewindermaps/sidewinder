//! sidewinder-tools: Sidewinder's diagnostics and measurements. Nothing in
//! production runs these (#113): the server and the daily build call only
//! `sidewinder`, and the server has only that binary. Places' and geocode's
//! are the cloud's (extended tools).
//!
//!     sidewinder-tools score-lines --graph data/graphs/missouri.byway --answers gh.json --out scored.json
//!     sidewinder-tools price-line --graph data/graphs/missouri.byway --model safer --line line.json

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
#[command(
    name = "sidewinder-tools",
    about = "Sidewinder's diagnostics and measurements (nothing in production runs these)"
)]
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
    /// Measure node-based potentials from the junction hierarchy on long
    /// legs (#87, milestone 2): each profile customized, its weights rounded
    /// down to f32 and to u16, and each leg searched with each and by
    /// Dijkstra. Writes nothing beside the graph.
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
