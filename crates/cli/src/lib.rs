//! The `sidewinder` command's code: one module per command under `commands`,
//! plus shared helpers (`maps`, `answers`). Offline diagnostics live in the
//! optional `sidewinder-tools` binary (`--features tools`).
use anyhow::{Result, bail};

pub mod answers;
pub mod commands;
pub mod maps;

pub fn parse_point(s: &str) -> Result<[f64; 2]> {
    let mut it = s.split(',').map(|x| x.trim().parse::<f64>());
    match (it.next(), it.next(), it.next()) {
        (Some(Ok(lon)), Some(Ok(lat)), None) => Ok([lon, lat]),
        _ => bail!("expected lon,lat, got {s}"),
    }
}

pub fn peak_rss_mb() -> f64 {
    sidewinder_core::memory::peak_rss_bytes() as f64 / 1_048_576.0
}

pub fn gib(bytes: usize) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}
