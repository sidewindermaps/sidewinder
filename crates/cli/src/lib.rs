//! The `sidewinder` command's code: one module per command under `commands`,
//! plus shared helpers (`maps`, `answers`). Offline diagnostics live in the
//! optional `sidewinder-tools` binary (`--features tools`).
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub mod answers;
pub mod commands;
pub mod gpx;
pub mod maps;

/// Removes an incomplete `.part` file on drop unless disarmed after atomic rename.
pub(crate) struct PartGuard(Option<PathBuf>);

impl PartGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.as_deref().expect("PartGuard accessed after disarm")
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn unique_part_path(out_path: &Path, fallback_name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let parent = out_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = out_path.file_name().and_then(|s| s.to_str()).unwrap_or(fallback_name);
    parent.join(format!(".{name}.part.{pid}.{seq}"))
}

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
