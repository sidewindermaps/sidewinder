//! Engine subcommands exposed by the `sidewinder` CLI and reusable as a library.
pub mod annotate;
pub mod areas;
pub mod build;
pub mod build_region;
pub mod busy_streets;
pub mod cells;
pub mod character;
pub mod clients;
pub mod demo;
pub mod extract_places;
pub mod fetch_dem;
pub mod hierarchy;
pub mod holes;
pub mod info;
pub mod pin;
pub mod route;
pub mod route_trips;
pub mod serve;
pub mod transit;
pub mod upgrade;
pub mod usage;

/// Subcommands of `sidewinder`, ordered by the core build-to-serve workflow.
/// A downstream binary can flatten `Command` alongside its own commands and
/// `serve` (`serve::Args`, `serve::app`, `serve::run`).
#[derive(clap::Subcommand)]
pub enum Command {
    /// Build a graph from an OpenStreetMap extract (and optional elevation tiles).
    #[command(display_order = 1)]
    Build(build::Args),
    /// Download Copernicus GLO-30 / GLO-90 elevation GeoTIFF tiles for a region.
    #[command(name = "fetch-dem", display_order = 2)]
    FetchDem(fetch_dem::Args),
    /// Extract named OpenStreetMap places to GeoJSON for `serve --place-list`.
    #[command(name = "extract-places", display_order = 3)]
    ExtractPlaces(extract_places::Args),
    /// Compute walk and Explore areas (parks, busy corridors, vibrant blocks) beside the graph.
    #[command(display_order = 4)]
    Areas(areas::Args),
    /// Compute street-snapped character channels (`.char`) beside the graph from OSM and/or custom GeoJSON.
    #[command(display_order = 5)]
    Character(character::Args),
    /// Build the long-trip contraction hierarchy and customize profile weights beside the graph.
    #[command(display_order = 6)]
    Hierarchy(hierarchy::Args),
    /// Plan a single route on the command line, printing summary stats and turn-by-turn steps.
    #[command(display_order = 7)]
    Route(route::Args),
    /// Build, re-link, or query GTFS public transit timetables.
    #[command(display_order = 9)]
    Transit(transit::Args),
    /// Print graph counts, build metadata, and section sizes.
    #[command(display_order = 10)]
    Info(info::Args),
    /// List the 1° elevation squares a graph covers ("lat lon junctions", south-west corners).
    #[command(name = "elevation-cells", alias = "cells", display_order = 11)]
    Cells(cells::Args),
    /// Report streets missing elevation data; exits non-zero when a square exceeds --min-km.
    #[command(name = "elevation-holes", alias = "holes", display_order = 12)]
    Holes(holes::Args),
    /// Lock or warm a graph's search sections in memory (mlock / page cache).
    #[command(display_order = 13)]
    Pin(pin::Args),
    /// Export busy streets, bridges, and traffic lights within a bounding box as JSON.
    #[command(name = "busy-streets", alias = "crossing-data", display_order = 14)]
    CrossingData(busy_streets::Args),
    /// Route a JSON batch of trips and record geometry, timings, and diagnostics.
    #[command(name = "route-trips", alias = "bench", display_order = 15)]
    Bench(route_trips::Args),
    /// Manage hashed API client keys and rate-limit plans in a clients.json store.
    #[command(display_order = 16)]
    Clients(clients::Args),
    /// Print daily and month-to-date request counts (without request or credential data).
    #[command(display_order = 17)]
    Usage(usage::Args),
    /// Convert a v4 `.swmap` graph (and optional `.areas` / `.char` sidecars) to the v5 hot/cold layout.
    #[command(display_order = 18)]
    Upgrade(upgrade::Args),
    /// Match a GPX track onto a graph and report distance, duration, busyness, infra, and crossings.
    #[command(display_order = 19)]
    Annotate(annotate::Args),
    /// Compile the bundled Tower Grove Park extract and open the local interactive viewer.
    #[command(display_order = 19)]
    Demo(demo::Args),
    /// Download a regional OpenStreetMap extract and build its graph, areas, hierarchy, and places.
    #[command(name = "build-region", display_order = 20)]
    BuildRegion(build_region::Args),
}

/// Runs one of `Command`'s subcommands.
pub fn run(cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Build(args) => build::run(args),
        Command::FetchDem(args) => fetch_dem::run(args),
        Command::ExtractPlaces(args) => extract_places::run(args),
        Command::Areas(args) => areas::run(args),
        Command::Character(args) => character::run(args),
        Command::Hierarchy(args) => hierarchy::run(args),
        Command::Route(args) => route::run(args),
        Command::Transit(args) => transit::run(args),
        Command::Info(args) => info::run(args),
        Command::Cells(args) => cells::run(args),
        Command::Holes(args) => holes::run(args),
        Command::Pin(args) => pin::run(args),
        Command::CrossingData(args) => busy_streets::run(args),
        Command::Bench(args) => route_trips::run(args),
        Command::Clients(args) => clients::run(args),
        Command::Usage(args) => usage::run(args),
        Command::Upgrade(args) => upgrade::run(args),
        Command::Annotate(args) => annotate::run(args),
        Command::Demo(args) => demo::run(args),
        Command::BuildRegion(args) => build_region::run(args),
    }
}
