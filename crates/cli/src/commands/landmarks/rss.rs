//! Opt-in current-RSS sampling for bench/landmark_memory.py. Samples our own
//! process: sandboxed hosts may forbid ps even when getrusage is available.
use std::time::Duration;

pub fn start() {
    if sidewinder_core::env::var_os("LANDMARK_RSS").is_none() {
        return;
    }
    std::thread::spawn(|| {
        loop {
            if let Some(bytes) = current() {
                eprintln!("landmark rss: {bytes}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

#[cfg(target_os = "macos")]
fn current() -> Option<u64> {
    let mut info: libc::mach_task_basic_info = unsafe { std::mem::zeroed() };
    let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
    // SAFETY: the buffer and count match MACH_TASK_BASIC_INFO; only our own
    // task is queried, and task_info retains no pointers.
    #[allow(deprecated)]
    let result = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            (&mut info as *mut libc::mach_task_basic_info).cast(),
            &mut count,
        )
    };
    (result == libc::KERN_SUCCESS).then_some(info.resident_size)
}

#[cfg(target_os = "linux")]
fn current() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no pointer arguments.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (size > 0).then(|| pages * size as u64)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn current() -> Option<u64> {
    None
}
