//! The customizer's start-time probes: memory and an optional external lock
//! file. Linux errors defer work; other hosts skip `/proc`.
use std::path::Path;

pub(super) fn check(lock_file: Option<&Path>, need: u64) -> Result<(), String> {
    check_at(lock_file, need, Path::new("/proc"), Path::new("/sys/fs/cgroup"), cfg!(target_os = "linux"))
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))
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
            let dir = cgroups.join(relative);
            let max = read(&dir.join("memory.max"))?;
            if max.trim() != "max" {
                let max: u64 = max.trim().parse().map_err(|_| "invalid cgroup memory.max")?;
                let anon = field(&read(&dir.join("memory.stat"))?, "anon")?;
                if max.saturating_sub(anon) < need {
                    return Err(format!("cgroup memory.max {max} minus anon {anon} bytes, need {need}"));
                }
            }
        } else {
            // A v1 hierarchy does not expose the v2 probes; no v2 limit.
            // A malformed v2 record must never silently bypass a probe.
            if cgroup.lines().any(|l| l.starts_with("0:")) || cgroup.trim().is_empty() {
                return Err("invalid cgroup v2 membership".into());
            }
        }
    }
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
        use std::os::fd::AsRawFd;
        // SAFETY: `lock` is a valid open file descriptor owned by this test.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        assert!(probe(1).unwrap_err().contains("lock file"));
        assert!(check_at(None, 1, &proc, &groups, true).is_ok(), "None skips lock probe");
        drop(lock);
        assert!(probe(1).is_ok());
        let lock = std::fs::File::open(&lock_path).unwrap();
        // SAFETY: `lock` is a valid open file descriptor owned by this test.
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "probe released immediately"
        );
        drop(lock);
        std::fs::write(&stat, "file 123\n").unwrap();
        assert!(probe(1).unwrap_err().contains("anon"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
