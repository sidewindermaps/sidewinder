//! `sidewinder hierarchy`: the hierarchy for long trips (`<graph>.hier`, #87).
use anyhow::Result;
use std::path::PathBuf;

pub mod build;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    graph: PathBuf,
    /// Where to write the hierarchy (default: beside the graph); the
    /// weights go beside it.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Measure only: write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Built-in profiles to customize (their models), comma-separated: the
    /// pool is safer,direct,explore,walk-direct,car. The old names (calm,
    /// alleycat, walk-local, car-no-motorways) still work. `safer-at-1600`
    /// is Safer at its detour cap's 1600 rung (#17): the retries at
    /// 1600 search on it, and those at 400 and 800 on a blend of it and
    /// Safer's own.
    #[arg(long, value_delimiter = ',', num_args = 1..)]
    customize: Vec<String>,
    /// Cells of at most this many junctions are ordered by minimum degree.
    #[arg(long, default_value_t = 64)]
    leaf: usize,
    /// Each end's share of a cell held as a flow's sources or sinks.
    #[arg(long, default_value_t = 0.25)]
    balance: f64,
    /// Threads (default: every core).
    #[arg(long)]
    threads: Option<usize>,
    /// A saved junction order (#87, 7f): reused where it's sound (the
    /// junctions it knows keep their order, new ones placed below their
    /// neighbours), else a fresh one is made; then the order used is
    /// saved here, unless --dry-run. A missing or unreadable file means
    /// a fresh order; failing to save one only warns.
    #[arg(long)]
    order_file: Option<PathBuf>,
    /// With --order-file: make a fresh order, and save it.
    #[arg(long)]
    fresh_order: bool,
    /// A fresh order when the last one's map is this many days older.
    #[arg(long, default_value_t = 7.0)]
    order_max_age_days: f64,
    /// A fresh order when more than this share of the junctions are new.
    #[arg(long, default_value_t = 0.02)]
    order_max_new: f64,
    /// A fresh order when the reused one's arcs a junction or tree depth
    /// are more than this share over the last fresh order's.
    #[arg(long, default_value_t = 0.05)]
    order_tolerance: f64,
    /// Milestone 1's measurement instead: the turn-expanded hierarchy
    /// (every direction a state, every mode's transitions), never written.
    #[arg(long)]
    expanded: bool,
    /// With --expanded: how the junction graph's cuts become states'
    /// places: `stretch` (a separator is the stretches cut) or
    /// `junction` (a separator is junctions, and each state takes its
    /// head junction's place).
    #[arg(long, default_value = "stretch")]
    lift: String,
    /// With --expanded: also build it with chains of degree-2 junctions
    /// collapsed, and report what that would save.
    #[arg(long)]
    collapse: bool,
    /// With --expanded: only the junctions in a box, west,south,east,north
    /// in degrees, and the stretches between them.
    #[arg(long)]
    within: Option<String>,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph,
        out,
        dry_run,
        customize,
        leaf,
        balance,
        threads,
        order_file,
        fresh_order,
        order_max_age_days,
        order_max_new,
        order_tolerance,
        expanded,
        lift,
        collapse,
        within,
    } = args;
    build::run(build::Args {
        graph,
        out,
        dry_run,
        customize,
        leaf,
        balance,
        threads,
        order_file,
        fresh_order,
        order_rules: sidewinder_core::hierarchy::reuse::Rules {
            max_age_days: order_max_age_days,
            max_new_share: order_max_new,
            tolerance: order_tolerance,
        },
        expanded,
        lift,
        collapse,
        within,
    })?;
    Ok(())
}
