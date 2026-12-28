//! `sidewinder hierarchy`: build the contraction hierarchy for long trips (`<graph>.hier`).
use anyhow::Result;
use std::path::PathBuf;

pub mod build;

#[derive(clap::Args)]
pub struct Args {
    /// Built graph file to build the hierarchy for.
    #[arg(long)]
    graph: PathBuf,
    /// Where to write the hierarchy (default: beside the graph); the
    /// weights go beside it.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Measure only: write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Omit downward topology (`down_first`/`down_head`/`down_arc`) from the
    /// written `.hier` file to save ~47% disk/memory (compatible with scalar
    /// customization, distance sidecars, and `SWTTCH02`/`SWTTCH03` turn-table
    /// CCH sidecars; only legacy `SWTTCH01` turn tables require downward topology).
    #[arg(long)]
    no_down: bool,
    /// Built-in profiles to customize (their models), comma-separated: e.g.
    /// `safer,direct,explore,walk-chill,walk-direct,car`. The old names (`calm`,
    /// `alleycat`, `walk-local`, `car-no-motorways`) still work. `safer-at-1600`
    /// customizes Safer at its detour cap's 1600 rung.
    #[arg(long, value_delimiter = ',', num_args = 1..)]
    customize: Vec<String>,
    /// Built-in profiles to customize as direct Turn-Table CCH sidecars
    /// (`<hier>.<key_hash>.tt`, `SWTTCH01`, `SWTTCH02`, or parametric `SWTTCH03`),
    /// comma-separated. Parametric profiles (`<base>-parametric`, e.g.
    /// `safer-parametric`, or `<base>-range-<dmin>-<dmax>`) always build as `SWTTCH03`.
    #[arg(long, value_delimiter = ',', num_args = 1..)]
    turn_tables: Vec<String>,
    /// Turn-table CCH sidecar binary format version (`1` = `SWTTCH01`,
    /// `2` = `SWTTCH02` for scalar / `SWTTCH03` for parametric, `3` = `SWTTCH03`
    /// for parametric / `SWTTCH02` for scalar). Defaults to `3` when all
    /// `--turn-tables` profiles are parametric, `2` when mixing parametric and
    /// scalar profiles, else `1`.
    #[arg(long)]
    tt_format: Option<u8>,
    /// Elimination-tree subtree size threshold for the `SWTTCH02`/`SWTTCH03` hot prefix (`>= 1`).
    #[arg(long, default_value_t = sidewinder_core::hierarchy::turn_table::DEFAULT_HOT_MIN)]
    tt_hot_min: u32,
    /// Build the symmetric physical-distance CCH sidecar (`<hier>.dist`, `SWDIST01`).
    #[arg(long)]
    distance: bool,
    /// Scope for `--distance` (`all` or `rider`).
    #[arg(long)]
    distance_scope: Option<String>,
    /// Skip top-down perfect customization pruning on `--turn-tables` (diagnostic).
    #[arg(long)]
    no_perfect_prune: bool,
    /// Load an existing `.hier` topology instead of recomputing nested dissection
    /// (writes customized sidecars beside `--out`, or beside `--from-hier` if omitted).
    #[arg(long)]
    from_hier: Option<PathBuf>,
    /// Store each direction a cheaper way through higher junctions beats as
    /// no way (perfect customization): the same potentials and routes,
    /// for about 1.85 times the triangles' time.
    #[arg(long)]
    prune_dominated: bool,
    /// Cells of at most this many junctions are ordered by minimum degree.
    #[arg(long, default_value_t = 256)]
    leaf: usize,
    /// Each end's share of a cell held as a flow's sources or sinks.
    #[arg(long, default_value_t = 0.25)]
    balance: f64,
    /// Worker threads (default: all available cores).
    #[arg(long)]
    threads: Option<usize>,
    /// Saved junction order file: reused where sound (known junctions keep
    /// their order, new ones placed below their neighbours), else computed
    /// fresh and saved here unless `--dry-run`.
    #[arg(long)]
    order_file: Option<PathBuf>,
    /// With --order-file: compute a fresh order and overwrite the saved file.
    #[arg(long)]
    fresh_order: bool,
    /// Rebuild fresh when the saved order's graph is older than this many days.
    #[arg(long, default_value_t = 7.0)]
    order_max_age_days: f64,
    /// Rebuild fresh when more than this fraction of junctions are new.
    #[arg(long, default_value_t = 0.02)]
    order_max_new: f64,
    /// Rebuild fresh when reused arcs/junction or tree depth exceed the fresh order by more than this fraction.
    #[arg(long, default_value_t = 0.05)]
    order_tolerance: f64,
    /// Measure a turn-expanded hierarchy instead of building the junction hierarchy (never written).
    #[arg(long)]
    expanded: bool,
    /// With --expanded: how cuts lift to states (`stretch` or `junction`).
    #[arg(long, default_value = "stretch")]
    lift: String,
    /// With --expanded: also measure with degree-2 chains collapsed.
    #[arg(long)]
    collapse: bool,
    /// With --expanded: restrict to junctions inside `west,south,east,north` degrees.
    #[arg(long, allow_hyphen_values = true)]
    within: Option<String>,
}

pub fn run(args: Args) -> Result<()> {
    let Args {
        graph,
        out,
        dry_run,
        no_down,
        customize,
        turn_tables,
        tt_format,
        tt_hot_min,
        distance,
        distance_scope,
        no_perfect_prune,
        from_hier,
        prune_dominated,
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
    let tt_format = resolve_tt_format(tt_format, &turn_tables);
    build::run(build::Args {
        graph,
        out,
        dry_run,
        no_down,
        customize,
        turn_tables,
        tt_format,
        tt_hot_min,
        distance,
        distance_scope,
        perfect_prune_tt: !no_perfect_prune,
        from_hier,
        prune_dominated,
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

/// Resolves `--tt-format`, defaulting to `3` when all `--turn-tables` profiles
/// are parametric, `2` when mixing parametric and scalar profiles, and `1`
/// otherwise.
pub(crate) fn resolve_tt_format(explicit: Option<u8>, turn_tables: &[String]) -> u8 {
    explicit.unwrap_or_else(|| {
        if !turn_tables.is_empty() && turn_tables.iter().any(|n| build::is_parametric_tt_name(n)) {
            if turn_tables.iter().all(|n| build::is_parametric_tt_name(n)) { 3 } else { 2 }
        } else {
            1
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn default_tt_format_mixed_parametric_and_scalar_without_flag() {
        let parsed = TestCli::try_parse_from([
            "hierarchy",
            "--graph",
            "region.swmap",
            "--no-down",
            "--turn-tables",
            "safer-parametric,car,direct",
        ])
        .expect("mixed --turn-tables --no-down without --tt-format must parse");
        assert!(parsed.args.no_down);
        assert_eq!(parsed.args.tt_format, None);
        assert_eq!(parsed.args.turn_tables, vec!["safer-parametric", "car", "direct"]);
        assert_eq!(resolve_tt_format(parsed.args.tt_format, &parsed.args.turn_tables), 2);

        let all_param = TestCli::try_parse_from(["hierarchy", "--graph", "region.swmap", "--no-down", "--turn-tables", "safer-parametric"])
            .expect("all parametric must parse");
        assert_eq!(resolve_tt_format(all_param.args.tt_format, &all_param.args.turn_tables), 3);

        let all_scalar = TestCli::try_parse_from(["hierarchy", "--graph", "region.swmap", "--turn-tables", "safer,direct"]).expect("all scalar must parse");
        assert_eq!(resolve_tt_format(all_scalar.args.tt_format, &all_scalar.args.turn_tables), 1);

        let explicit = TestCli::try_parse_from([
            "hierarchy",
            "--graph",
            "region.swmap",
            "--turn-tables",
            "safer-parametric,direct",
            "--tt-format",
            "3",
        ])
        .expect("explicit --tt-format must parse");
        assert_eq!(resolve_tt_format(explicit.args.tt_format, &explicit.args.turn_tables), 3);
    }
}
