//! The commands production and the checks run: the daily build and the
//! server's units (deploy/), the guards and the tests.
pub mod areas;
pub mod build;
pub mod busy_streets;
pub mod cells;
pub mod clients;
pub mod hierarchy;
pub mod holes;
pub mod info;
pub mod landmarks;
pub mod pin;
pub mod route;
pub mod route_trips;
pub mod serve;
pub mod transit;
pub mod usage;

/// The engine's commands, as a library (design notes 4.1):
/// a binary flattens them beside its own and its `serve` (`serve::Args`,
/// `serve::app`, `serve::run`). Each one's `display_order` keeps `--help` in
/// the one order the `sidewinder` command has always listed.
#[derive(clap::Subcommand)]
pub enum Command {
    /// Manage the hashed client store (run with sudo on the server).
    #[command(display_order = 3)]
    Clients(clients::Args),
    /// Print daily counts, without request or credential data.
    #[command(display_order = 5)]
    Usage(usage::Args),
    /// Build a graph from an extract (and elevation tiles).
    #[command(display_order = 6)]
    Build(build::Args),
    /// What's in a graph.
    #[command(display_order = 7)]
    Info(info::Args),
    /// One route, with its turns. Name a model (`--model`, with `--params`
    /// to change a number), or say it as a client does: `--mode` and
    /// `--profile`, then `--preferences` and `--modifiers`.
    #[command(display_order = 8)]
    Route(route::Args),
    /// Busy streets, bridges and traffic lights in a box, in the shape of
    /// a client's crossing tiles, for the bench.
    #[command(name = "busy-streets", alias = "crossing-data", display_order = 13)]
    CrossingData(busy_streets::Args),
    /// Transit timetables (#98): build one for a region's map, or plan a trip.
    #[command(display_order = 15)]
    Transit(transit::Args),
    /// Work out each stretch's map areas for walks (busy streets, parks,
    /// vibrant blocks) and write them beside the graph (`<graph>.areas`).
    #[command(display_order = 16)]
    Areas(areas::Args),
    /// The 1° squares a graph has junctions or line points in, a line each ("lat lon
    /// junctions", south-west corners): the elevation tiles it needs, and
    /// which are towns and cities (GLO-30) or open country (GLO-90).
    #[command(name = "elevation-cells", alias = "cells", display_order = 18)]
    Cells(cells::Args),
    /// Where a map's streets have no elevation: the share of stretch points
    /// without it, and the 1° squares with streets and no elevation at all (a
    /// missing or unreadable tile: routes there read as flat). Exits non-zero
    /// when any square with `--min-km` of streets or more has none; squares
    /// partly without (coasts, piers) are listed but pass.
    #[command(name = "elevation-holes", alias = "holes", display_order = 19)]
    Holes(holes::Args),
    /// Keep maps' search and answer sections and map areas in memory (mlock),
    /// so the first trip in a city doesn't wait on the disks, until stopped. Pages locked
    /// here stay in memory for every process, the server's included.
    #[command(display_order = 20)]
    Pin(pin::Args),
    /// Build the hierarchy for long trips (`<graph>.hier`, #87): the
    /// junctions ordered by nested dissection and contracted; and with
    /// `--customize`, each profile's weights on it (`<graph>.hier.<key
    /// hash>`, u16). Prints its size, the elimination tree's depth, each
    /// customization's times, and peak memory.
    #[command(display_order = 21)]
    Hierarchy(hierarchy::Args),
    /// Work out landmarks for long trips (`<graph>.alt`), a set per model.
    #[command(display_order = 22)]
    Landmarks(landmarks::Args),
    /// Route a set of trips in the bench route format.
    #[command(name = "route-trips", alias = "bench", display_order = 23)]
    Bench(route_trips::Args),
}

/// Runs one of `Command`'s commands.
pub fn run(cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Clients(args) => clients::run(args),
        Command::Usage(args) => usage::run(args),
        Command::Build(args) => build::run(args),
        Command::Info(args) => info::run(args),
        Command::Route(args) => route::run(args),
        Command::CrossingData(args) => busy_streets::run(args),
        Command::Transit(args) => transit::run(args),
        Command::Areas(args) => areas::run(args),
        Command::Cells(args) => cells::run(args),
        Command::Holes(args) => holes::run(args),
        Command::Pin(args) => pin::run(args),
        Command::Hierarchy(args) => hierarchy::run(args),
        Command::Landmarks(args) => landmarks::run(args),
        Command::Bench(args) => route_trips::run(args),
    }
}
