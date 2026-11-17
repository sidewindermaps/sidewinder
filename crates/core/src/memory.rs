//! The process's memory, as the builds report it.

/// The process's peak resident memory so far, in bytes (getrusage's
/// `ru_maxrss`: bytes on macOS, KiB on Linux).
pub fn peak_rss_bytes() -> u64 {
    // SAFETY: getrusage fills the struct it's given and keeps no pointer.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let v = u.ru_maxrss as u64;
    if cfg!(target_os = "macos") { v } else { v * 1024 }
}
