//! The customizer's start-time probes: memory and an optional external lock
//! file. Linux errors defer work; other hosts skip `/proc`.
use std::path::Path;

pub(super) fn check(lock_file: Option<&Path>, need: u64) -> Result<(), String> {
    check_at(lock_file, need, Path::new("/proc"), Path::new("/sys/fs/cgroup"), cfg!(target_os = "linux"))
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

fn field(text: &str, name: &str) -> Result<u64, String> {
    text.lines()
        .find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == name).then(|| words.next()?.parse().ok()).flatten()
        })
        .ok_or_else(|| format!("missing or invalid {name}"))
}

fn check_at(lock_file: Option<&Path>, need: u64, proc: &Path, cgroups: &Path, linux: bool) -> Result<(), String> {
    if linux {
        let host = field(&read(&proc.join("meminfo"))?, "MemAvailable:")?.saturating_mul(1024);
        if host < need {
            return Err(format!("host MemAvailable {host} bytes, need {need}"));
        }
        let cgroup = read(&proc.join("self/cgroup"))?;
        if let Some(path) = cgroup.lines().find_map(|l| l.strip_prefix("0::")) {
            let relative = Path::new(path.trim_start_matches('/'));
            if relative.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
                return Err("invalid cgroup path".into());
            }
            let mut tightest: Option<(u64, u64)> = None;
            for ancestor in relative.ancestors() {
                let dir = if ancestor.as_os_str().is_empty() {
                    cgroups.to_path_buf()
                } else {
                    cgroups.join(ancestor)
                };
                let Some(max) = read_optional(&dir.join("memory.max"))? else {
                    continue;
                };
                if max.trim() == "max" {
                    continue;
                }
                let max: u64 = max.trim().parse().map_err(|_| "invalid cgroup memory.max")?;
                let anon = match read_optional(&dir.join("memory.stat"))? {
                    Some(stat) => field(&stat, "anon")?,
                    None => 0,
                };
                let avail = max.saturating_sub(anon);
                if tightest.is_none_or(|(best_max, best_anon)| avail < best_max.saturating_sub(best_anon)) {
                    tightest = Some((max, anon));
                }
            }
            if let Some((max, anon)) = tightest
                && max.saturating_sub(anon) < need
            {
                return Err(format!("cgroup memory.max {max} minus anon {anon} bytes, need {need}"));
            }
        } else {
            // A v1 hierarchy does not expose the v2 probes; no v2 limit.
            // A malformed v2 record must never silently bypass a probe.
            if cgroup.lines().any(|l| l.starts_with("0:")) || cgroup.trim().is_empty() {
                return Err("invalid cgroup v2 membership".into());
            }
        }
    }
    check_lock(lock_file)
}

/// Non-blocking read-only shared flock probe on `lock_file`.
///
/// Returns `Ok(())` when `lock_file` is `None`, does not exist, or can be
/// locked shared without blocking; returns `Err` when another process holds an
/// exclusive lock (e.g., an active map rebuild). The descriptor is dropped
/// immediately so no lock is held during customization.
pub(super) fn check_lock(lock_file: Option<&Path>) -> Result<(), String> {
    let Some(path) = lock_file else {
        return Ok(());
    };
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("opening {} read-only: {e}", path.display())),
    };
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: flock uses the open descriptor only. Dropping file releases
        // the shared probe immediately; it is never held during customization.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("lock file unavailable: {err}"));
        }
    }
    drop(file);
    Ok(())
}

#[cfg(test)]
pub(super) fn try_lock_exclusive(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: `file` is a valid open descriptor owned by the caller.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_cgroup_and_read_only_lock_probes() {
        let root = std::env::temp_dir().join(format!("sidewinder-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        let groups = root.join("cgroups");
        let lock_path = root.join("customizer.lock");
        std::fs::create_dir_all(proc.join("self")).unwrap();
        std::fs::create_dir_all(groups.join("service")).unwrap();
        let mem = proc.join("meminfo");
        let max = groups.join("service/memory.max");
        let stat = groups.join("service/memory.stat");
        std::fs::write(&mem, "MemAvailable: 1 kB\n").unwrap();
        std::fs::write(proc.join("self/cgroup"), "0::/service\n").unwrap();
        std::fs::write(&max, "4096\n").unwrap();
        std::fs::write(&stat, "file 100000\nanon 2048\n").unwrap();
        let probe = |need| check_at(Some(&lock_path), need, &proc, &groups, true);
        assert!(probe(1025).unwrap_err().contains("MemAvailable"));
        std::fs::write(&mem, "MemAvailable: 100 kB\n").unwrap();
        assert!(probe(2049).unwrap_err().contains("minus anon"));
        assert!(probe(2048).is_ok(), "boundary inclusive; file cache ignored");
        std::fs::write(&max, "max\n").unwrap();
        assert!(probe(5000).is_ok());
        std::fs::write(&max, "invalid").unwrap();
        assert!(probe(1).unwrap_err().contains("memory.max"));
        assert!(
            check_at(Some(&lock_path), u64::MAX, &proc, &groups, false).is_ok(),
            "non-Linux skips /proc probes"
        );
        std::fs::write(&max, "4096").unwrap();
        let lock = std::fs::File::create(&lock_path).unwrap();
        assert!(try_lock_exclusive(&lock));
        assert!(probe(1).unwrap_err().contains("lock file"));
        assert!(check_at(None, 1, &proc, &groups, true).is_ok(), "None skips lock probe");
        drop(lock);
        assert!(probe(1).is_ok());
        let lock = std::fs::File::open(&lock_path).unwrap();
        assert!(try_lock_exclusive(&lock), "probe released immediately");
        drop(lock);
        std::fs::write(&stat, "file 123\n").unwrap();
        assert!(probe(1).unwrap_err().contains("anon"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn host_root_cgroup_without_memory_max_uses_mem_available() {
        let root = std::env::temp_dir().join(format!("sidewinder-probe-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        let groups = root.join("cgroups");
        std::fs::create_dir_all(proc.join("self")).unwrap();
        std::fs::create_dir_all(&groups).unwrap();
        std::fs::write(proc.join("meminfo"), "MemAvailable: 100 kB\n").unwrap();
        std::fs::write(proc.join("self/cgroup"), "0::/\n").unwrap();
        // Host root cgroup v2 has no memory.max file.
        assert!(check_at(None, 100 * 1024, &proc, &groups, true).is_ok());
        assert!(check_at(None, 100 * 1024 + 1, &proc, &groups, true).unwrap_err().contains("MemAvailable"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn container_root_cgroup_with_memory_max_enforces_limit() {
        let root = std::env::temp_dir().join(format!("sidewinder-probe-container-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        let groups = root.join("cgroups");
        std::fs::create_dir_all(proc.join("self")).unwrap();
        std::fs::create_dir_all(&groups).unwrap();
        std::fs::write(proc.join("meminfo"), "MemAvailable: 100000 kB\n").unwrap();
        std::fs::write(proc.join("self/cgroup"), "0::/\n").unwrap();
        // Private cgroup namespace (container): 0::/ with /sys/fs/cgroup/memory.max present.
        std::fs::write(groups.join("memory.max"), "8192\n").unwrap();
        std::fs::write(groups.join("memory.stat"), "file 4096\nanon 2048\n").unwrap();
        assert!(check_at(None, 6144, &proc, &groups, true).is_ok());
        assert!(check_at(None, 6145, &proc, &groups, true).unwrap_err().contains("minus anon"));
        // Without memory.stat, memory.max is still enforced with anon = 0.
        std::fs::remove_file(groups.join("memory.stat")).unwrap();
        assert!(check_at(None, 8192, &proc, &groups, true).is_ok());
        assert!(check_at(None, 8193, &proc, &groups, true).unwrap_err().contains("minus anon"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn child_cgroup_enforces_tightest_parent_slice_limit() {
        let root = std::env::temp_dir().join(format!("sidewinder-probe-parent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        let groups = root.join("cgroups");
        let slice = groups.join("system.slice");
        let service = slice.join("sidewinder.service");
        std::fs::create_dir_all(proc.join("self")).unwrap();
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(proc.join("meminfo"), "MemAvailable: 100000 kB\n").unwrap();
        std::fs::write(proc.join("self/cgroup"), "0::/system.slice/sidewinder.service\n").unwrap();
        // Child has unlimited memory.max = max; parent slice has a tight numeric limit.
        std::fs::write(service.join("memory.max"), "max\n").unwrap();
        std::fs::write(service.join("memory.stat"), "anon 512\n").unwrap();
        std::fs::write(slice.join("memory.max"), "4096\n").unwrap();
        std::fs::write(slice.join("memory.stat"), "anon 1024\n").unwrap();
        assert!(check_at(None, 3072, &proc, &groups, true).is_ok());
        assert!(check_at(None, 3073, &proc, &groups, true).unwrap_err().contains("minus anon"));
        // Child with a looser numeric limit still yields to the tighter parent slice limit.
        std::fs::write(service.join("memory.max"), "16384\n").unwrap();
        assert!(check_at(None, 3072, &proc, &groups, true).is_ok());
        assert!(check_at(None, 3073, &proc, &groups, true).unwrap_err().contains("4096 minus anon 1024"));
        // Child with an even tighter limit wins over parent slice.
        std::fs::write(service.join("memory.max"), "2048\n").unwrap();
        assert!(check_at(None, 1536, &proc, &groups, true).is_ok());
        assert!(check_at(None, 1537, &proc, &groups, true).unwrap_err().contains("2048 minus anon 512"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
