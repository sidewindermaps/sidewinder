//! The process's memory, as the builds report it.

/// The process's peak resident memory so far, in bytes (getrusage's
/// `ru_maxrss`: bytes on macOS, KiB on Linux).
pub fn peak_rss_bytes() -> u64 {
    // SAFETY: `libc::rusage` is a plain C struct for which all-zeros is valid.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `getrusage` writes only to the valid mutable `rusage` pointer and retains no reference.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
    let v = u.ru_maxrss as u64;
    if cfg!(target_os = "macos") { v } else { v * 1024 }
}
