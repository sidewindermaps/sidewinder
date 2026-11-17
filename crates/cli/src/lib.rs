//! The `sidewinder` command's code: one module a command under `commands`,
//! and what several share (`maps`, `answers`). The diagnostics are a second
//! binary, `sidewinder-tools` (src/bin/sidewinder-tools), on top of this.
use anyhow::{Result, bail};

pub mod answers;
pub mod commands;
pub mod maps;

pub fn parse_point(s: &str) -> Result<[f64; 2]> {
    let mut it = s.split(',').map(|x| x.trim().parse::<f64>());
    match (it.next(), it.next()) {
        (Some(Ok(lon)), Some(Ok(lat))) => Ok([lon, lat]),
        _ => bail!("expected lon,lat, got {s}"),
    }
}

pub fn peak_rss_mb() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    // macOS reports bytes; Linux reports kilobytes.
    if cfg!(target_os = "macos") {
        ru.ru_maxrss as f64 / 1048576.0
    } else {
        ru.ru_maxrss as f64 / 1024.0
    }
}

pub fn gib(bytes: usize) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}
