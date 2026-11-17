//! `sidewinder usage`: daily counts, without request or credential data.
use super::clients;
use anyhow::Result;
use std::path::PathBuf;

#[derive(clap::Args)]
pub struct Args {
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long)]
    day: Option<String>,
}

pub fn run(args: Args) -> Result<()> {
    let Args { dir, day } = args;
    clients::usage(dir, day)?;
    Ok(())
}
