//! `sidewinder usage`: daily counts, without request or credential data.
use super::clients;
use anyhow::Result;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    /// Usage directory containing daily count files (defaults to `$STATE_DIRECTORY/usage`).
    #[arg(long)]
    dir: Option<PathBuf>,
    /// UTC date to report in `YYYY-MM-DD` format (defaults to today).
    #[arg(long)]
    day: Option<String>,
}

pub fn run(args: Args) -> Result<()> {
    let Args { dir, day } = args;
    clients::usage(dir, day)?;
    Ok(())
}
