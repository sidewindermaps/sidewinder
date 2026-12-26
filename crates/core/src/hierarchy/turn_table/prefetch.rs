//! Advisory batched page prefetching (`mincore` warm gate + coalesced
//! `MADV_WILLNEED` waves) for cold Turn-Table CCH climbs and shortcut unpacking.
//!
//! Warm routes stay within noise floor by probing a tiny representative sample
//! (at most 4-5 pages that are guaranteed to be read on every warm run of the
//! query and never touched during end-snapping/seeding) using `mincore`; when
//! all sampled pages are already resident, prefetching returns immediately with
//! zero heap allocations and zero `madvise` syscalls. When any sampled page is
//! missing from the page cache, the elimination-tree climb and level-by-level
//! unpack issue coalesced, sorted `MADV_WILLNEED` waves so the OS block layer
//! can merge and parallelize reads instead of taking sequential page faults.
//!
//! All syscalls (`mincore`, `madvise`) are advisory and degrade cleanly to
//! no-ops if disallowed by seccomp (`EPERM`/`ENOSYS`) or on non-Unix targets.

use super::TurnTable;
use super::unpack::UnpackTask;
use super::v2::{V2_BLOCK_SHIFT, V2Data};
use super::v3::V3Data;
use crate::cost::Metric;
use crate::graph::{Graph, GraphLayout, NONE};
use crate::sections::{MappedSlice, page_size};
use bytemuck::Pod;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

const STATE_UNINIT: u8 = 0;
const STATE_ENABLED: u8 = 1;
const STATE_DISABLED: u8 = 2;

static ENABLED: AtomicU8 = AtomicU8::new(STATE_UNINIT);
/// Latched if the OS/seccomp rejects `mincore` or `madvise` with `EPERM`/`ENOSYS`.
static SYSCALL_DENIED: AtomicBool = AtomicBool::new(false);

static STAT_WAVES: AtomicU64 = AtomicU64::new(0);
static STAT_COALESCED_RANGES: AtomicU64 = AtomicU64::new(0);
static STAT_MADVISE_CALLS: AtomicU64 = AtomicU64::new(0);
static STAT_BYTES: AtomicU64 = AtomicU64::new(0);
static STAT_MADVISE_NS: AtomicU64 = AtomicU64::new(0);

/// Cumulative cold-prefetch counters (updated only when a cold wave fires;
/// zero overhead on warm queries).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub waves: u64,
    pub coalesced_ranges: u64,
    pub madvise_calls: u64,
    pub bytes: u64,
    pub madvise_ns: u64,
}

/// Returns cumulative cold-prefetch counters since process start or [`reset_stats`].
pub fn stats() -> Stats {
    Stats {
        waves: STAT_WAVES.load(Ordering::Relaxed),
        coalesced_ranges: STAT_COALESCED_RANGES.load(Ordering::Relaxed),
        madvise_calls: STAT_MADVISE_CALLS.load(Ordering::Relaxed),
        bytes: STAT_BYTES.load(Ordering::Relaxed),
        madvise_ns: STAT_MADVISE_NS.load(Ordering::Relaxed),
    }
}

/// Resets cumulative cold-prefetch counters to zero (useful for benchmarks/tests).
pub fn reset_stats() {
    STAT_WAVES.store(0, Ordering::Relaxed);
    STAT_COALESCED_RANGES.store(0, Ordering::Relaxed);
    STAT_MADVISE_CALLS.store(0, Ordering::Relaxed);
    STAT_BYTES.store(0, Ordering::Relaxed);
    STAT_MADVISE_NS.store(0, Ordering::Relaxed);
}

/// Direction bitmask for ranks collected along elimination-tree climbs.
const DIR_FWD: u8 = 1;
const DIR_BWD: u8 = 2;
const DIR_BOTH: u8 = DIR_FWD | DIR_BWD;

/// Maximum coalesced `madvise(MADV_WILLNEED)` ranges issued in one wave.
pub(crate) const MAX_PREFETCH_RANGES: usize = 2_048;
/// Maximum total bytes prefetched in one wave (32 MiB).
pub(crate) const MAX_PREFETCH_BYTES: usize = 32 * 1024 * 1024;
/// Maximum total bytes prefetched across all waves of a single query/matrix
/// session (64 MiB), preventing page-cache thrashing in tight cgroups.
pub(crate) const MAX_QUERY_PREFETCH_BYTES: usize = 64 * 1024 * 1024;
/// Maximum bytes passed to a single Linux `madvise(MADV_WILLNEED)` syscall so
/// `force_page_cache_ra` does not silently truncate tails past ~128 KiB.
#[cfg(all(unix, not(target_os = "macos")))]
const MAX_LINUX_MADVISE_BYTES: usize = 128 * 1024;
/// Minimum and maximum elimination-tree ranks prefetched above the src/dst
/// LCA on a bidirectional climb (`lca.clamp(MIN, MAX)` scales prefetch depth
/// cleanly with trip distance while avoiding continental top-separator
/// over-prefetching on short local trips).
const MIN_RANKS_ABOVE_LCA: usize = 48;
const MAX_RANKS_ABOVE_LCA: usize = 256;
/// Maximum ranks prefetched on a unidirectional or disconnected climb.
const MAX_RANKS_UNIDIR: usize = 2_048;
/// Maximum wavefront levels batched during cold shortcut unpacking before
/// falling back to ordinary DFS (guards pathological deep comb trees).
pub(crate) const MAX_UNPACK_WAVES: usize = 32;
/// Maximum descending-rank common neighbors inspected in Wave C1 (before
/// filtering out empty `arc_len == 0` arcs) per shortcut.
const MAX_WITNESS_RAW_PROBES: usize = 24;
/// Maximum non-empty (`len_u > 0 && len_v > 0`) candidate witnesses prefetched
/// per shortcut in Wave C2.
const MAX_WITNESS_NONEMPTY: usize = 8;
/// Direct-mapped per-query advised-page cache size (power of two; 128 KiB when
/// allocated on a cold query, 0 bytes on warm queries — covers the full 64 MiB
/// query budget on Linux 4 KiB pages without cache evictions).
const SEEN_PAGE_SLOTS: usize = 16_384;
const SEEN_PAGE_MASK: usize = SEEN_PAGE_SLOTS - 1;

/// Enables or disables Turn-Table CCH cold-trip prefetching process-wide.
///
/// Primarily intended for A/B benchmarks and tests; defaults to enabled unless
/// `SIDEWINDER_TT_PREFETCH` is set to `0`/`false`/`off`/`no`. Re-enabling also
/// clears any previously latched `EPERM`/`ENOSYS` denial state.
pub fn set_enabled(enabled: bool) {
    if enabled {
        SYSCALL_DENIED.store(false, Ordering::Relaxed);
    }
    ENABLED.store(if enabled { STATE_ENABLED } else { STATE_DISABLED }, Ordering::Relaxed);
}

#[cfg(any(test, feature = "test-support"))]
std::thread_local! {
    static FORCE_COLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Thread-local RAII guard that forces Turn-Table CCH warm gates to report
/// coldness so tests can exercise cold climb and unpack prefetch paths
/// deterministically (including on Linux where `MADV_DONTNEED` does not evict
/// clean file-backed page cache pages).
#[cfg(any(test, feature = "test-support"))]
pub struct ForceColdGuard {
    prev: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ForceColdGuard {
    fn drop(&mut self) {
        FORCE_COLD.with(|c| c.set(self.prev));
    }
}

/// Forces Turn-Table CCH cold prefetching on the calling thread until the
/// returned guard is dropped.
#[cfg(any(test, feature = "test-support"))]
pub fn force_cold_guard() -> ForceColdGuard {
    let prev = FORCE_COLD.with(|c| c.replace(true));
    ForceColdGuard { prev }
}

/// Sets the calling thread's forced-cold test override directly.
#[cfg(any(test, feature = "test-support"))]
pub fn set_force_cold(force: bool) {
    FORCE_COLD.with(|c| c.set(force));
}

#[inline(always)]
fn is_force_cold() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        FORCE_COLD.with(std::cell::Cell::get)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        false
    }
}

/// Returns whether Turn-Table CCH cold-trip prefetching is currently enabled.
#[inline]
pub fn is_enabled() -> bool {
    let state = ENABLED.load(Ordering::Relaxed);
    if state == STATE_ENABLED {
        return !SYSCALL_DENIED.load(Ordering::Relaxed);
    }
    if state == STATE_DISABLED {
        return false;
    }
    init_enabled()
}

#[cold]
#[inline(never)]
fn init_enabled() -> bool {
    let disabled = crate::env::var("TT_PREFETCH")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"));
    let state = if disabled { STATE_DISABLED } else { STATE_ENABLED };
    let _ = ENABLED.compare_exchange(STATE_UNINIT, state, Ordering::Relaxed, Ordering::Relaxed);
    ENABLED.load(Ordering::Relaxed) == STATE_ENABLED && !SYSCALL_DENIED.load(Ordering::Relaxed)
}

/// Page-aligned memory range `[start, end)` strictly inside a valid mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageRange {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// Residency status detected by the warm gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Coldness {
    pub(super) hier_or_tt: bool,
    pub(super) swmap: bool,
}

impl Coldness {
    #[inline(always)]
    pub(super) fn any(self) -> bool {
        self.hier_or_tt || self.swmap
    }
}

/// Summary returned by climb prefetching (zero-cost register values).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PrefetchReport {
    pub(super) cold: Coldness,
    pub(super) calls: usize,
    pub(super) bytes: usize,
}

/// Reusable scratch buffers for cold climb & wavefront unpack prefetching.
/// Stays completely empty (0 bytes allocated) on warm queries.
#[derive(Default)]
pub(super) struct PrefetchScratch {
    ranks: Vec<(u32, u8)>,
    active_nodes: Vec<u32>,
    loop_idxs: Vec<usize>,
    ranges: Vec<PageRange>,
    /// Direct-mapped cache of page addresses already advised during this cold
    /// query/matrix session so later climb/unpack waves never re-issue
    /// redundant `madvise` syscalls.
    advised_pages: Vec<usize>,
    /// Cumulative bytes issued across all waves in the current query session.
    query_bytes: usize,
    /// Whether `advised_pages` and `query_bytes` have been initialized for the
    /// current query/matrix session (lazy so warm queries do 0 allocations).
    session_active: bool,
    edges: Vec<u32>,
    pub(super) unpack_cur: Vec<UnpackTask>,
    pub(super) unpack_next: Vec<UnpackTask>,
    pub(super) unpack_emitted: Vec<u32>,
    /// Candidate witness tuples `(task_idx, z, z_u_arc, z_v_arc)`.
    pub(super) unpack_witnesses: Vec<(u32, u32, u32, u32)>,
}

impl PrefetchScratch {
    pub(crate) fn bytes(&self) -> usize {
        self.ranks.capacity() * std::mem::size_of::<(u32, u8)>()
            + self.active_nodes.capacity() * 4
            + self.loop_idxs.capacity() * std::mem::size_of::<usize>()
            + self.ranges.capacity() * std::mem::size_of::<PageRange>()
            + self.advised_pages.capacity() * std::mem::size_of::<usize>()
            + self.edges.capacity() * 4
            + (self.unpack_cur.capacity() + self.unpack_next.capacity()) * std::mem::size_of::<UnpackTask>()
            + self.unpack_emitted.capacity() * 4
            + self.unpack_witnesses.capacity() * std::mem::size_of::<(u32, u32, u32, u32)>()
    }

    /// Marks the start of a new query or matrix request without allocating.
    /// The first cold wave in this session lazily resets `advised_pages`, and
    /// subsequent waves/targets in the same session share the dedup cache and
    /// byte budget.
    #[inline]
    pub(super) fn reset_session(&mut self) {
        self.session_active = false;
        self.query_bytes = 0;
    }

    /// Returns whether this query/matrix session has already reached the
    /// per-query total byte cap (`MAX_QUERY_PREFETCH_BYTES`).
    #[inline]
    pub(crate) fn budget_exhausted(&self) -> bool {
        self.query_bytes >= MAX_QUERY_PREFETCH_BYTES
    }

    #[cfg(test)]
    pub(super) fn exhaust_budget_for_test(&mut self) {
        self.ensure_session();
        self.query_bytes = MAX_QUERY_PREFETCH_BYTES;
    }

    /// Lazily initializes `advised_pages` and `query_bytes` on the first cold
    /// wave of the active query/matrix session.
    fn ensure_session(&mut self) {
        if !self.session_active {
            if self.advised_pages.len() != SEEN_PAGE_SLOTS {
                self.advised_pages.resize(SEEN_PAGE_SLOTS, 0);
            } else {
                self.advised_pages.fill(0);
            }
            self.query_bytes = 0;
            self.session_active = true;
        }
    }

    #[inline]
    fn flush(&mut self) -> (usize, usize) {
        flush_wave_dedup_with_caps(
            &mut self.ranges,
            &mut self.advised_pages,
            &mut self.query_bytes,
            MAX_PREFETCH_BYTES,
            MAX_QUERY_PREFETCH_BYTES,
        )
    }
}

#[inline]
fn page_slot(page_addr: usize, page_shift: u32) -> usize {
    let key = (page_addr >> page_shift) as u64;
    (key.wrapping_mul(0x9e37_79b9_7f4a_7c15u64) as usize) & SEEN_PAGE_MASK
}

#[inline]
fn is_page_advised(advised: &[usize], page_addr: usize, page_shift: u32) -> bool {
    advised.len() == SEEN_PAGE_SLOTS && advised[page_slot(page_addr, page_shift)] == page_addr
}

#[inline]
fn record_page_advised(advised: &mut [usize], page_addr: usize, page_shift: u32) {
    if advised.len() == SEEN_PAGE_SLOTS {
        advised[page_slot(page_addr, page_shift)] = page_addr;
    }
}

// ---------------------------------------------------------------------------
// Isolated OS FFI helpers
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[inline]
fn is_denied_errno() -> bool {
    matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM | libc::ENOSYS))
}

/// Queries whether the single system page at `page_addr` is resident in core.
///
/// Returns `Some(true)` if resident, `Some(false)` if not resident, or `None`
/// if the OS returned an error (latching `SYSCALL_DENIED` on `EPERM`/`ENOSYS`).
#[cfg(unix)]
#[inline]
pub(crate) fn is_page_resident(page_addr: usize, page: usize) -> Option<bool> {
    debug_assert!(page.is_power_of_two());
    debug_assert!(page_addr != 0 && page_addr & (page - 1) == 0);
    let mut flag = 0u8;
    // SAFETY: Caller guarantees `page_addr` is page-aligned and belongs to a
    // live mapped slice covering at least one readable byte in this page.
    // `flag` holds 1 byte, matching `(page + page - 1) / page == 1` across
    // both Linux (`*mut c_uchar`) and BSD/macOS (`*mut c_char`).
    let rc = unsafe { libc::mincore(page_addr as *mut libc::c_void, page, (&mut flag as *mut u8).cast()) };
    if rc == 0 {
        Some((flag & 1) != 0)
    } else {
        if is_denied_errno() {
            SYSCALL_DENIED.store(true, Ordering::Relaxed);
        }
        None
    }
}

#[cfg(not(unix))]
#[inline]
pub(crate) fn is_page_resident(_page_addr: usize, _page: usize) -> Option<bool> {
    Some(true)
}

/// Returns the calling thread's cumulative major page fault count (`ru_majflt`)
/// on Linux (`RUSAGE_THREAD`), or `None` if unsupported or denied.
#[cfg(target_os = "linux")]
#[inline]
fn thread_major_faults() -> Option<i64> {
    // SAFETY: `ru` is initialized by `getrusage` when it returns 0.
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_THREAD, &mut ru) == 0 {
            // `c_long` is `i64` on 64-bit Linux and `i32` on 32-bit Linux.
            #[allow(clippy::unnecessary_cast)]
            Some(ru.ru_majflt as i64)
        } else {
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[inline]
fn thread_major_faults() -> Option<i64> {
    None
}

/// Issues a single `madvise(MADV_WILLNEED)` syscall for `[addr, addr + len)`.
/// Returns `Ok(true)` if `madvise` succeeded (`rc == 0`), `Ok(false)` on a
/// transient/advisory failure (`EAGAIN`, `ENOMEM`, `EIO`, etc.), or `Err(())`
/// if rejected with `EPERM`/`ENOSYS` (latching `SYSCALL_DENIED`).
#[cfg(unix)]
#[inline]
fn madvise_willneed(addr: usize, len: usize) -> Result<bool, ()> {
    // SAFETY: `[addr, addr + len)` is aligned to the owning live mapped page
    // and clamped within the backing `Mmap` bounds (or live slice end when
    // unmapped). `MADV_WILLNEED` is purely advisory read-ahead and never
    // modifies mapped memory contents.
    let rc = unsafe { libc::madvise(addr as *mut libc::c_void, len, libc::MADV_WILLNEED) };
    if rc == 0 {
        Ok(true)
    } else if is_denied_errno() {
        SYSCALL_DENIED.store(true, Ordering::Relaxed);
        Err(())
    } else {
        Ok(false)
    }
}

/// Advises the OS kernel to begin readahead for `[range.start, range.end)`.
///
/// Chunks contiguous ranges to stay inside each OS's optimal asynchronous
/// readahead window:
/// - On Linux (and non-macOS Unix): chunks to `<= 128 KiB` so `force_page_cache_ra`
///   never truncates tails past `max(io_pages, ra_pages)`.
/// - On macOS: chunks to `page_size` (16 KiB on arm64) so XNU's `vm_map_willneed`
///   stays on the asynchronous `advisory_read` fast path instead of falling back
///   to synchronous cluster I/O.
///
/// Marks pages in `advised` and charges `issued_bytes` ONLY when `madvise`
/// returned `0` (transient failures like `EAGAIN`/`ENOMEM`/`EIO` are neither
/// marked advised nor charged). Returns `(syscalls_issued, bytes_issued, denied)`.
#[cfg(unix)]
#[inline]
pub(crate) fn madvise_willneed_chunked(range: PageRange, advised: &mut [usize], page: usize, page_shift: u32) -> (usize, usize, bool) {
    debug_assert!(range.start != 0 && range.start < range.end);
    #[cfg(target_os = "macos")]
    let max_chunk = page;
    #[cfg(not(target_os = "macos"))]
    let max_chunk = MAX_LINUX_MADVISE_BYTES.max(page);

    let mut addr = range.start;
    let mut syscalls = 0usize;
    let mut issued_bytes = 0usize;
    while addr < range.end {
        let len = (range.end - addr).min(max_chunk);
        match madvise_willneed(addr, len) {
            Ok(true) => {
                syscalls += 1;
                issued_bytes += len;
                let mut p = addr;
                let chunk_end = addr + len;
                while p < chunk_end {
                    record_page_advised(advised, p, page_shift);
                    p += page;
                }
                addr = chunk_end;
            }
            Ok(false) => {
                addr += len;
            }
            Err(()) => return (syscalls, issued_bytes, true),
        }
    }
    (syscalls, issued_bytes, false)
}

#[cfg(not(unix))]
#[inline]
pub(crate) fn madvise_willneed_chunked(_range: PageRange, _advised: &mut [usize], _page: usize, _page_shift: u32) -> (usize, usize, bool) {
    (0, 0, false)
}

// ---------------------------------------------------------------------------
// Page-range alignment, clamping, sorting, and coalescing
// ---------------------------------------------------------------------------

/// Aligns `[sub_start, sub_end)` to a page-aligned `PageRange`, clamped strictly
/// inside `mmap_bounds` (when known) or `slice_end`.
#[inline]
pub(crate) fn align_and_clamp(sub_start: usize, sub_end: usize, slice_end: usize, mmap_bounds: Option<(usize, usize)>, page: usize) -> Option<PageRange> {
    if sub_start >= sub_end || sub_start == 0 {
        return None;
    }
    let mask = page - 1;
    let mut start = sub_start & !mask;
    let mut end = sub_end.saturating_add(mask) & !mask;
    if end == 0 {
        end = sub_end;
    }
    match mmap_bounds {
        Some((m_base, m_end)) => {
            if sub_start < m_base || sub_end > m_end {
                return None;
            }
            start = start.max(m_base);
            end = end.min(m_end);
        }
        None => {
            end = end.min(slice_end);
        }
    }
    (start < end).then_some(PageRange { start, end })
}

#[inline]
pub(crate) fn push_slice_range<T>(out: &mut Vec<PageRange>, slice: &[T], lo: usize, hi: usize, mmap_bounds: Option<(usize, usize)>, page: usize) {
    let elem = std::mem::size_of::<T>();
    if elem == 0 || lo >= hi || lo >= slice.len() {
        return;
    }
    let hi = hi.min(slice.len());
    let base = slice.as_ptr() as usize;
    let slice_end = base + std::mem::size_of_val(slice);
    let sub_start = base + lo * elem;
    let sub_end = base + hi * elem;
    if let Some(r) = align_and_clamp(sub_start, sub_end, slice_end, mmap_bounds, page) {
        out.push(r);
    }
}

#[inline]
pub(crate) fn push_mapped_range<T: Pod>(out: &mut Vec<PageRange>, slice: &MappedSlice<T>, lo: usize, hi: usize, page: usize) {
    let Some(bounds) = slice.mmap_bounds() else {
        return;
    };
    push_slice_range(out, slice.as_slice(), lo, hi, Some(bounds), page);
}

/// Sorts and merges overlapping or contiguous page ranges in place.
pub(crate) fn coalesce_ranges(ranges: &mut Vec<PageRange>) {
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|r| (r.start, r.end));
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let next = ranges[read];
        if next.start <= ranges[write].end {
            if next.end > ranges[write].end {
                ranges[write].end = next.end;
            }
        } else {
            write += 1;
            ranges[write] = next;
        }
    }
    ranges.truncate(write + 1);
}

/// Coalesces `ranges`, filters out pages already advised earlier in this
/// session, enforces per-wave call/byte caps and per-query total byte caps,
/// issues chunked `madvise(MADV_WILLNEED)` marking `advised` ONLY for issued
/// bytes, and clears `ranges` (preserving capacity).
pub(crate) fn flush_wave_dedup_with_caps(
    ranges: &mut Vec<PageRange>,
    advised: &mut [usize],
    query_bytes: &mut usize,
    max_wave_bytes: usize,
    max_query_bytes: usize,
) -> (usize, usize) {
    if ranges.is_empty() {
        return (0, 0);
    }
    if *query_bytes >= max_query_bytes || max_wave_bytes == 0 {
        ranges.clear();
        return (0, 0);
    }
    coalesce_ranges(ranges);
    let page = page_size();
    let page_shift = page.trailing_zeros();
    let mut coalesced = 0usize;
    let mut syscalls = 0usize;
    let mut wave_bytes = 0usize;
    let t0 = std::time::Instant::now();

    let issue_run = |start: usize,
                     end: usize,
                     advised: &mut [usize],
                     coalesced: &mut usize,
                     syscalls: &mut usize,
                     wave_bytes: &mut usize,
                     query_bytes: &mut usize|
     -> bool {
        if *coalesced >= MAX_PREFETCH_RANGES || *wave_bytes >= max_wave_bytes || *query_bytes >= max_query_bytes {
            return false;
        }
        let budget = (max_wave_bytes - *wave_bytes).min(max_query_bytes - *query_bytes);
        let len = (end - start).min(budget);
        if len == 0 {
            return false;
        }
        let (issued_calls, issued_bytes, denied) = madvise_willneed_chunked(PageRange { start, end: start + len }, advised, page, page_shift);
        if issued_bytes > 0 {
            *coalesced += 1;
            *syscalls += issued_calls;
            *wave_bytes += issued_bytes;
            *query_bytes += issued_bytes;
        }
        !denied && *coalesced < MAX_PREFETCH_RANGES && *wave_bytes < max_wave_bytes && *query_bytes < max_query_bytes
    };

    'outer: for &r in ranges.iter() {
        if coalesced >= MAX_PREFETCH_RANGES || wave_bytes >= max_wave_bytes || *query_bytes >= max_query_bytes {
            break;
        }
        // Walk page-by-page within `r` WITHOUT marking `advised` ahead of time,
        // collecting maximal un-advised sub-runs and marking ONLY bytes actually
        // issued inside `madvise_willneed_chunked`.
        let mut cur_start = 0usize;
        let mut cur_end = 0usize;
        let mut addr = r.start;
        while addr < r.end {
            let next_end = (addr + page).min(r.end);
            if !is_page_advised(advised, addr, page_shift) {
                if cur_start == 0 {
                    cur_start = addr;
                    cur_end = next_end;
                } else {
                    cur_end = next_end;
                }
            } else if cur_start != 0 {
                let keep_going = issue_run(cur_start, cur_end, advised, &mut coalesced, &mut syscalls, &mut wave_bytes, query_bytes);
                cur_start = 0;
                if !keep_going {
                    break 'outer;
                }
            }
            addr += page;
        }
        if cur_start != 0 && !issue_run(cur_start, cur_end, advised, &mut coalesced, &mut syscalls, &mut wave_bytes, query_bytes) {
            break 'outer;
        }
    }
    ranges.clear();
    if coalesced > 0 {
        STAT_WAVES.fetch_add(1, Ordering::Relaxed);
        STAT_COALESCED_RANGES.fetch_add(coalesced as u64, Ordering::Relaxed);
        STAT_MADVISE_CALLS.fetch_add(syscalls as u64, Ordering::Relaxed);
        STAT_BYTES.fetch_add(wave_bytes as u64, Ordering::Relaxed);
        STAT_MADVISE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    (coalesced, wave_bytes)
}

/// Coalesces and flushes `ranges` without cross-wave deduplication.
#[cfg(test)]
pub(crate) fn flush_wave(ranges: &mut Vec<PageRange>) -> (usize, usize) {
    let mut qb = 0usize;
    flush_wave_dedup_with_caps(ranges, &mut [], &mut qb, MAX_PREFETCH_BYTES, MAX_QUERY_PREFETCH_BYTES)
}

// ---------------------------------------------------------------------------
// Zero-regression warm gate (`mincore` sampling + Linux `ru_majflt` fallback)
// ---------------------------------------------------------------------------

struct ProbeSet {
    page: usize,
    seen: [usize; 16],
    len: usize,
    last_majflt: Option<i64>,
}

impl ProbeSet {
    #[inline]
    fn new(page: usize) -> Self {
        Self {
            page,
            seen: [0; 16],
            len: 0,
            last_majflt: None,
        }
    }

    /// Probes residency of the page holding `slice[idx]`.
    ///
    /// When `mincore_ok` is `true`, uses `mincore(2)` without dereferencing
    /// `slice[idx]`. When `mincore_ok` is `false` (Linux >= 5.0 unowned
    /// read-only mappings where `mincore` masks all pages to resident), samples
    /// `RUSAGE_THREAD` `ru_majflt` across a read of `slice[idx]`.
    ///
    /// Returns `Some(true)` if resident (or already probed resident),
    /// `Some(false)` if non-resident / major-faulted, or `None` if `mincore`
    /// itself failed with an OS error.
    #[inline]
    fn probe_elem<T: Copy>(&mut self, slice: &[T], idx: usize, mincore_ok: bool) -> Option<bool> {
        if idx >= slice.len() || std::mem::size_of::<T>() == 0 {
            return Some(true);
        }
        let addr = (slice.as_ptr() as usize) + idx * std::mem::size_of::<T>();
        let page_addr = addr & !(self.page - 1);
        for &p in &self.seen[..self.len] {
            if p == page_addr {
                return Some(true);
            }
        }
        if self.len < self.seen.len() {
            self.seen[self.len] = page_addr;
            self.len += 1;
        }
        if mincore_ok {
            is_page_resident(page_addr, self.page)
        } else {
            let before = self.last_majflt.or_else(thread_major_faults);
            // SAFETY: `idx < slice.len()` was verified above and `T: Copy`, so
            // `&slice[idx]` is valid, aligned, and readable. `read_volatile`
            // guarantees the load cannot be elided across Rust/LLVM versions.
            let _ = unsafe { std::ptr::read_volatile(&slice[idx]) };
            let (Some(before), Some(after)) = (before, thread_major_faults()) else {
                return Some(true);
            };
            self.last_majflt = Some(after);
            Some(after <= before)
        }
    }
}

/// Probes a `(node_first, payload)` CSR pair for rank `r` WITHOUT dereferencing
/// `node_first[r]` before checking its residency (closing the empty-seed blind
/// spot). Returns `Some((is_cold, has_entries))` or `None` on syscall error.
#[inline]
fn probe_csr_rank<T: Copy>(probes: &mut ProbeSet, first: &[u32], payload: &[T], r: u32, mincore_ok: bool) -> Option<(bool, bool)> {
    let ri = r as usize;
    if ri + 1 >= first.len() {
        return Some((false, false));
    }
    if !probes.probe_elem(first, ri, mincore_ok)? {
        return Some((true, true));
    }
    let lo = first[ri] as usize;
    let hi = first[ri + 1] as usize;
    if lo < hi {
        let resident = probes.probe_elem(payload, lo, mincore_ok)?;
        Some((!resident, true))
    } else {
        Some((false, false))
    }
}

/// Probes a small representative set of seed pages across `.tt`, `.hier`, and
/// `.swmap` that are (a) NEVER touched by `seed_snap_ends` and (b) GUARANTEED
/// to be read on iteration 1 of every warm run of this query.
///
/// Warm path cost: a handful of unique `mincore` (or `RUSAGE_THREAD` on
/// unowned read-only Linux files) checks with zero heap allocations.
fn probe_coldness(tt: &TurnTable, g: &Graph, order: &[u32], fwd_seeds: &[u32], bwd_seeds: &[u32]) -> Coldness {
    if is_force_cold() {
        return Coldness { hier_or_tt: true, swmap: true };
    }
    let rf = fwd_seeds.iter().copied().filter(|&r| r != NONE).min();
    let rb = bwd_seeds.iter().copied().filter(|&r| r != NONE).min();
    if rf.is_none() && rb.is_none() {
        return Coldness::default();
    }

    let Some(v1) = tt.v1() else {
        return Coldness::default();
    };
    let h = &*tt.topology;
    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let mut cold = Coldness::default();
    let tt_mapped = tt.mapping().is_some();
    let tt_rel = v1.up_node_first.mincore_reliable();
    let hier_mapped = h.up_head.mapping().is_some() || h.up_first.mapping().is_some();
    let hier_rel = h.up_first.mincore_reliable();
    let sw_rel = g.mincore_reliable;

    // 1. Probe `.tt` forward & backward seeds (`node_first` BEFORE reading it,
    //    then `weights[lo]` if non-empty).
    let mut rf_active_sw = !tt_mapped;
    let mut rb_active_sw = !tt_mapped;

    if tt_mapped {
        if let Some(r) = rf {
            let Some((is_cold, has_up)) = probe_csr_rank(&mut probes, &v1.up_node_first, &v1.up_weights, r, tt_rel) else {
                return Coldness::default();
            };
            rf_active_sw = has_up || rf == rb;
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
        if !cold.hier_or_tt
            && let Some(r) = rb
        {
            let Some((is_cold, has_dn)) = probe_csr_rank(&mut probes, &v1.down_node_first, &v1.down_weights, r, tt_rel) else {
                return Coldness::default();
            };
            rb_active_sw = has_dn || rf == rb;
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
    }

    // 2. Independently probe `.hier` (`up_first` -> `up_head`) even when `.tt`
    //    was mapped and resident (`.hier` is a separate file).
    if !cold.hier_or_tt && hier_mapped {
        if let Some(r) = rf
            && (!tt_mapped || rf_active_sw)
        {
            let Some((is_cold, _)) = probe_csr_rank(&mut probes, &h.up_first, &h.up_head, r, hier_rel) else {
                return Coldness::default();
            };
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
        if !cold.hier_or_tt
            && let Some(r) = rb
            && Some(r) != rf
            && (!tt_mapped || rb_active_sw)
        {
            let Some((is_cold, _)) = probe_csr_rank(&mut probes, &h.up_first, &h.up_head, r, hier_rel) else {
                return Coldness::default();
            };
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
    }

    // 3. Independently probe `.swmap` `node_flags[order[r]]` for BOTH active
    //    origin (`rf`) and destination (`rb`) seeds even when `.tt`/`.hier`
    //    were warm (catches warm-city -> cold-town destination pages).
    let check_rf_sw = cold.hier_or_tt || rf_active_sw;
    let check_rb_sw = cold.hier_or_tt || rb_active_sw;
    if check_rf_sw
        && let Some(r) = rf
        && let Some(&v) = order.get(r as usize)
        && v != NONE
    {
        match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }
    if !cold.swmap
        && check_rb_sw
        && let Some(r) = rb
        && Some(r) != rf
        && let Some(&v) = order.get(r as usize)
        && v != NONE
    {
        match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }

    cold
}

/// Independent warm gate before shortcut unpacking (called only when the climb
/// tested warm) so warm-ends / cold-middle trips or cold `.hier` `down_*`
/// sections still trigger batched wavefront unpacking (`run_unpack_cold`).
pub(super) fn probe_unpack_coldness(tt: &TurnTable, g: &Graph, order: &[u32], stack: &[UnpackTask]) -> Coldness {
    if !is_enabled() || stack.is_empty() {
        return Coldness::default();
    }
    if is_force_cold() {
        return Coldness { hier_or_tt: true, swmap: true };
    }

    // Collect up to 2 representative non-leaf shortcuts (prioritizing the
    // middle of the shortcut chain near `meet_rank`, where warm-ends /
    // cold-middle cold pages live) plus at most 1 direct leaf edge.
    let mut non_leaf = [None; 2];
    let mut direct_leaf_e: Option<usize> = None;
    let mid = stack.len() / 2;
    for offset in 0..stack.len() {
        let idx = if offset % 2 == 0 {
            mid.saturating_add(offset / 2)
        } else {
            mid.saturating_sub(offset / 2 + 1)
        };
        let Some(&task) = stack.get(idx) else {
            continue;
        };
        if let UnpackTask::Shortcut(s) = task {
            if s.first_de == s.last_de {
                if direct_leaf_e.is_none() {
                    direct_leaf_e = Some((s.first_de >> 1) as usize);
                }
            } else if non_leaf[0].is_none() {
                non_leaf[0] = Some(s);
            } else if non_leaf[1].is_none() {
                non_leaf[1] = Some(s);
                if direct_leaf_e.is_some() {
                    break;
                }
            }
        }
    }

    let Some(down) = tt.down.as_deref() else {
        return Coldness::default();
    };
    let down_mapped = down.first.mapping().is_some();
    let down_rel = down.first.mincore_reliable();
    let sw_rel = g.mincore_reliable;
    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let mut cold = Coldness::default();
    let mut sampled_child_z: Option<u32> = None;

    if down_mapped {
        for s in non_leaf.into_iter().flatten() {
            let lo = if s.upward { s.u } else { s.v } as usize;
            let hi = if s.upward { s.v } else { s.u } as usize;
            for r in [lo, hi] {
                if cold.hier_or_tt {
                    break;
                }
                let Some(first_res) = probes.probe_elem(&down.first, r, down_rel) else {
                    return Coldness::default();
                };
                if !first_res {
                    cold.hier_or_tt = true;
                    break;
                }
                let a = down.first[r] as usize;
                let b = down.first[r + 1] as usize;
                if a < b {
                    // `step_unpack_shortcut` ALWAYS reads `down.head[b - 1]`
                    // first (descending scan), guaranteeing zero false colds.
                    let Some(head_res) = probes.probe_elem(&down.head, b - 1, down_rel) else {
                        return Coldness::default();
                    };
                    if !head_res {
                        cold.hier_or_tt = true;
                        break;
                    }
                    if sampled_child_z.is_none() {
                        sampled_child_z = Some(down.head[b - 1]);
                    }
                }
            }
            if cold.hier_or_tt {
                break;
            }
        }
    }

    if let Some(e) = direct_leaf_e {
        let res = match g.layout {
            GraphLayout::V5 { edges_hot, .. } => probes.probe_elem(edges_hot, e, sw_rel),
            GraphLayout::V4 { edge_len, .. } => probes.probe_elem(edge_len, e, sw_rel),
        };
        match res {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }

    // If `down_*` already tested cold (off the warm path), also check a middle
    // child's `.swmap` `node_flags` at zero warm-path cost.
    if cold.hier_or_tt
        && !cold.swmap
        && let Some(z) = sampled_child_z
        && let Some(&v) = order.get(z as usize)
        && v != NONE
    {
        match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }

    cold
}

// ---------------------------------------------------------------------------
// Climb rank collection & batched waves
// ---------------------------------------------------------------------------

/// Collects merged elimination-tree climb ranks in strictly ascending order
/// alongside directional masks (`DIR_FWD`, `DIR_BWD`), returning the index of
/// the lowest common ancestor (first `DIR_BOTH` rank) if one exists.
fn collect_climb_ranks(parent: &[u32], fwd_seeds: &[u32], bwd_seeds: &[u32], out: &mut Vec<(u32, u8)>) -> Option<usize> {
    out.clear();
    let mut lca_idx = None;

    if fwd_seeds.len() <= 2 && bwd_seeds.len() <= 2 {
        let mut cursors = [NONE; 4];
        let mut masks = [0u8; 4];
        let mut n = 0usize;
        for &r in fwd_seeds {
            if r != NONE {
                cursors[n] = r;
                masks[n] = DIR_FWD;
                n += 1;
            }
        }
        for &r in bwd_seeds {
            if r != NONE {
                cursors[n] = r;
                masks[n] = DIR_BWD;
                n += 1;
            }
        }
        loop {
            let mut min_r = NONE;
            for &c in &cursors[..n] {
                if c < min_r {
                    min_r = c;
                }
            }
            if min_r == NONE {
                break;
            }
            let mut mask = 0u8;
            let next_p = parent[min_r as usize];
            let mut advanced = false;
            for i in 0..n {
                if cursors[i] == min_r {
                    mask |= masks[i];
                    if !advanced {
                        cursors[i] = next_p;
                        advanced = true;
                    } else {
                        cursors[i] = NONE;
                    }
                }
            }
            if next_p != NONE {
                let mut first_idx = None;
                for i in 0..n {
                    if cursors[i] == next_p {
                        if let Some(fi) = first_idx {
                            masks[fi] |= masks[i];
                            cursors[i] = NONE;
                        } else {
                            masks[i] |= mask;
                            first_idx = Some(i);
                        }
                    }
                }
            }
            if lca_idx.is_none() && mask == DIR_BOTH {
                lca_idx = Some(out.len());
            }
            out.push((min_r, mask));
            if let Some(lca) = lca_idx {
                let extra = lca.clamp(MIN_RANKS_ABOVE_LCA, MAX_RANKS_ABOVE_LCA);
                if out.len() >= lca + extra {
                    break;
                }
            }
            if out.len() >= MAX_RANKS_UNIDIR {
                break;
            }
        }
        return lca_idx;
    }

    // General path for multi-seed car enclave queries.
    let mut heap: BinaryHeap<Reverse<(u32, u8)>> = BinaryHeap::with_capacity(fwd_seeds.len() + bwd_seeds.len());
    for &r in fwd_seeds {
        if r != NONE {
            heap.push(Reverse((r, DIR_FWD)));
        }
    }
    for &r in bwd_seeds {
        if r != NONE {
            heap.push(Reverse((r, DIR_BWD)));
        }
    }
    while let Some(Reverse((x, mut mask))) = heap.pop() {
        while let Some(&Reverse((nx, nmask))) = heap.peek() {
            if nx == x {
                mask |= nmask;
                heap.pop();
            } else {
                break;
            }
        }
        if lca_idx.is_none() && mask == DIR_BOTH {
            lca_idx = Some(out.len());
        }
        out.push((x, mask));
        if let Some(lca) = lca_idx {
            let extra = lca.clamp(MIN_RANKS_ABOVE_LCA, MAX_RANKS_ABOVE_LCA);
            if out.len() >= lca + extra {
                break;
            }
        }
        if out.len() >= MAX_RANKS_UNIDIR {
            break;
        }
        let next_p = parent[x as usize];
        if next_p != NONE {
            heap.push(Reverse((next_p, mask)));
        }
    }
    lca_idx
}

/// Runs the warm gate and, if cold, issues staged batched `MADV_WILLNEED` waves
/// covering `.hier`, `.tt`, and `.swmap` arrays touched along the climb.
pub(super) fn prefetch_climb(
    tt: &TurnTable,
    g: &Graph,
    m: &Metric,
    order: &[u32],
    fwd_seeds: &[u32],
    bwd_seeds: &[u32],
    sc: &mut PrefetchScratch,
) -> PrefetchReport {
    if !is_enabled() || sc.budget_exhausted() {
        return PrefetchReport::default();
    }
    let cold = probe_coldness(tt, g, order, fwd_seeds, bwd_seeds);
    if !cold.any() {
        return PrefetchReport::default();
    }

    let h = &*tt.topology;
    sc.ensure_session();
    if sc.budget_exhausted() {
        return PrefetchReport { cold, calls: 0, bytes: 0 };
    }
    let _lca = collect_climb_ranks(&h.parent, fwd_seeds, bwd_seeds, &mut sc.ranks);
    if sc.ranks.is_empty() {
        return PrefetchReport { cold, calls: 0, bytes: 0 };
    }

    let (calls, bytes) = run_rank_waves(tt, g, m, order, cold, sc);
    PrefetchReport { cold, calls, bytes }
}

/// Probes ALL sampled ranks in `samples` across `.tt`, `.hier`, and `.swmap`
/// (instead of collapsing to `.min()`) for `TurnTableTargetSelection::new`.
fn probe_target_selection_coldness(tt: &TurnTable, g: &Graph, order: &[u32], samples: &[u32]) -> Coldness {
    if is_force_cold() {
        return Coldness { hier_or_tt: true, swmap: true };
    }
    let Some(v1) = tt.v1() else {
        return Coldness::default();
    };
    let h = &*tt.topology;
    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let mut cold = Coldness::default();
    let tt_mapped = tt.mapping().is_some();
    let tt_rel = v1.down_node_first.mincore_reliable();
    let hier_mapped = h.up_head.mapping().is_some() || h.up_first.mapping().is_some();
    let hier_rel = h.up_first.mincore_reliable();
    let sw_rel = g.mincore_reliable;

    for &r in samples {
        if r == NONE {
            continue;
        }
        let mut active_sw = !tt_mapped;
        if tt_mapped && !cold.hier_or_tt {
            let Some((is_cold, has_dn)) = probe_csr_rank(&mut probes, &v1.down_node_first, &v1.down_weights, r, tt_rel) else {
                return Coldness::default();
            };
            active_sw = has_dn;
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
        if hier_mapped && !cold.hier_or_tt {
            let Some((is_cold, _)) = probe_csr_rank(&mut probes, &h.up_first, &h.up_head, r, hier_rel) else {
                return Coldness::default();
            };
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
        if !cold.swmap
            && (cold.hier_or_tt || active_sw)
            && let Some(&v) = order.get(r as usize)
            && v != NONE
        {
            match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
                Some(false) => cold.swmap = true,
                None => return Coldness::default(),
                Some(true) => {}
            }
        }
        if cold.hier_or_tt && cold.swmap {
            break;
        }
    }
    cold
}

/// Prefetches `.hier`, `.tt` (downward), and `.swmap` arrays for an already-collected
/// descending rank list in `TurnTableTargetSelection::new`.
pub(super) fn prefetch_target_selection(tt: &TurnTable, g: &Graph, m: &Metric, order: &[u32], ranks: &[u32]) -> PrefetchReport {
    if !is_enabled() || ranks.is_empty() {
        return PrefetchReport::default();
    }
    let len = ranks.len();
    let samples = [ranks[0], ranks[len / 3], ranks[(len * 2) / 3], ranks[len - 1]];
    let cold = probe_target_selection_coldness(tt, g, order, &samples);
    if !cold.any() {
        return PrefetchReport::default();
    }
    let mut sc = PrefetchScratch::default();
    sc.ensure_session();
    if sc.budget_exhausted() {
        return PrefetchReport { cold, calls: 0, bytes: 0 };
    }
    // `ranks` is descending; iterate ascending so loop cursor galloping works in order.
    sc.ranks.extend(ranks.iter().rev().take(MAX_RANKS_UNIDIR).map(|&r| (r, DIR_BWD)));
    let (calls, bytes) = run_rank_waves(tt, g, m, order, cold, &mut sc);
    PrefetchReport { cold, calls, bytes }
}

/// Advances a monotonic cursor into `tt.loop_nodes` to find `x`, mirroring
/// `query::loops_at_cursor`.
#[inline]
fn find_loop_index(nodes: &[u32], x: u32, cursor: &mut usize) -> Option<usize> {
    let rest = &nodes[*cursor..];
    let mut lo = 0usize;
    let mut step = 1usize;
    while step < rest.len() && rest[step] < x {
        lo = step;
        step <<= 1;
    }
    let hi = (step + 1).min(rest.len());
    match rest[lo..hi].binary_search(&x) {
        Ok(rel) => {
            let i = *cursor + lo + rel;
            *cursor = i + 1;
            Some(i)
        }
        Err(_) => None,
    }
}

/// Pushes `.swmap` edge arrays touched during turn evaluation and weight checks.
#[inline]
fn push_edge_arrays(ranges: &mut Vec<PageRange>, g: &Graph, e: usize, need_ways: bool, is_car: bool, include_weight_fields: bool, page: usize) {
    let de_base = e * 2;
    push_slice_range(ranges, g.de_bearing, de_base, de_base + 2, None, page);
    match g.layout {
        GraphLayout::V5 { edges_hot, edge_climb_q, .. } => {
            push_slice_range(ranges, edges_hot, e, e + 1, None, page);
            if include_weight_fields && !is_car {
                push_slice_range(ranges, edge_climb_q, e, e + 1, None, page);
            }
        }
        GraphLayout::V4 {
            edge_from,
            edge_to,
            edge_way,
            edge_len,
            edge_climb,
            ..
        } => {
            push_slice_range(ranges, edge_from, e, e + 1, None, page);
            push_slice_range(ranges, edge_to, e, e + 1, None, page);
            if need_ways || include_weight_fields {
                push_slice_range(ranges, edge_way, e, e + 1, None, page);
            }
            if is_car || include_weight_fields {
                push_slice_range(ranges, edge_len, e, e + 1, None, page);
            }
            if include_weight_fields && !is_car {
                push_slice_range(ranges, edge_climb, e, e + 1, None, page);
            }
        }
    }
    if include_weight_fields && !is_car && !g.edge_area.is_empty() {
        push_slice_range(ranges, g.edge_area, e, e + 1, None, page);
    }
}

#[inline]
fn push_way_arrays(ranges: &mut Vec<PageRange>, g: &Graph, way: usize, is_car: bool, page: usize) {
    match g.layout {
        GraphLayout::V5 { ways_hot, .. } => {
            push_slice_range(ranges, ways_hot, way, way + 1, None, page);
        }
        GraphLayout::V4 { ways, .. } => {
            push_slice_range(ranges, ways, way, way + 1, None, page);
        }
    }
    if is_car {
        push_slice_range(ranges, g.car_ways, way, way + 1, None, page);
    }
}

/// Executes the staged prefetch waves for `(rank, dir_mask)` entries in `sc.ranks`.
fn run_rank_waves(tt: &TurnTable, g: &Graph, m: &Metric, order: &[u32], cold: Coldness, sc: &mut PrefetchScratch) -> (usize, usize) {
    let Some(v1) = tt.v1() else {
        return (0, 0);
    };
    let h = &*tt.topology;
    let n_states = h.n_states().max(1);
    let page = page_size();
    let mut total_calls = 0usize;
    let mut total_bytes = 0usize;
    let has_loops = !v1.loop_nodes.is_empty();

    // Wave 1: rank-indexed CSR offsets, loop_bits, 1-page interpolated loop_nodes,
    // and node-indexed `.swmap` headers (`first_out`, `node_flags`).
    sc.ranges.clear();
    for &(x, mask) in &sc.ranks {
        let xi = x as usize;
        if cold.hier_or_tt {
            push_mapped_range(&mut sc.ranges, &h.up_first, xi, xi + 2, page);
            if mask & DIR_FWD != 0 {
                push_mapped_range(&mut sc.ranges, &v1.up_node_first, xi, xi + 2, page);
            }
            if mask & DIR_BWD != 0 {
                push_mapped_range(&mut sc.ranges, &v1.down_node_first, xi, xi + 2, page);
            }
            push_mapped_range(&mut sc.ranges, &v1.loop_bits, xi >> 5, (xi >> 5) + 1, page);
            if has_loops {
                let est = ((xi as u64 * v1.loop_nodes.len() as u64) / n_states as u64) as usize;
                let idx = est.min(v1.loop_nodes.len() - 1);
                push_mapped_range(&mut sc.ranges, &v1.loop_nodes, idx, idx + 1, page);
            }
        }
        if cold.swmap {
            let v = order[xi] as usize;
            push_slice_range(&mut sc.ranges, g.first_out, v, v + 2, None, page);
            push_slice_range(&mut sc.ranges, g.node_flags, v, v + 1, None, page);
        }
    }
    let (c, b) = sc.flush();
    total_calls += c;
    total_bytes += b;
    if sc.budget_exhausted() {
        return (total_calls, total_bytes);
    }

    // Wave 2: `.hier` `up_head`, `.tt` `arc_len`/`ports`/`weights`/`loop_first`,
    // and `.swmap` `arc_de` (only for ranks that have non-empty entries or can meet!).
    sc.active_nodes.clear();
    sc.loop_idxs.clear();
    let mut loop_cursor = 0usize;

    for &(x, mask) in &sc.ranks {
        let xi = x as usize;
        let mut rank_active = !cold.hier_or_tt;
        if cold.hier_or_tt {
            let mut has_up = false;
            let mut has_dn = false;
            if mask & DIR_FWD != 0 {
                let up_lo = v1.up_node_first[xi] as usize;
                let up_hi = v1.up_node_first[xi + 1] as usize;
                if up_lo < up_hi {
                    has_up = true;
                    push_mapped_range(&mut sc.ranges, &v1.up_ports, up_lo, up_hi, page);
                    push_mapped_range(&mut sc.ranges, &v1.up_weights, up_lo, up_hi, page);
                }
            }
            if mask & DIR_BWD != 0 {
                let dn_lo = v1.down_node_first[xi] as usize;
                let dn_hi = v1.down_node_first[xi + 1] as usize;
                if dn_lo < dn_hi {
                    has_dn = true;
                    push_mapped_range(&mut sc.ranges, &v1.down_ports, dn_lo, dn_hi, page);
                    push_mapped_range(&mut sc.ranges, &v1.down_weights, dn_lo, dn_hi, page);
                }
            }
            if has_up || has_dn {
                let arc_lo = h.up_first[xi] as usize;
                let arc_hi = h.up_first[xi + 1] as usize;
                if arc_lo < arc_hi {
                    push_mapped_range(&mut sc.ranges, &h.up_head, arc_lo, arc_hi, page);
                    if has_up {
                        push_mapped_range(&mut sc.ranges, &v1.up_arc_len, arc_lo, arc_hi, page);
                    }
                    if has_dn {
                        push_mapped_range(&mut sc.ranges, &v1.down_arc_len, arc_lo, arc_hi, page);
                    }
                }
            }
            rank_active = has_up || has_dn || mask == DIR_BOTH;
            if rank_active
                && has_loops
                && v1.has_loop(x)
                && let Some(idx) = find_loop_index(&v1.loop_nodes, x, &mut loop_cursor)
            {
                push_mapped_range(&mut sc.ranges, &v1.loop_first, idx, idx + 2, page);
                sc.loop_idxs.push(idx);
            }
        }
        if cold.swmap && rank_active {
            let v = order[xi];
            let vi = v as usize;
            let a_lo = g.first_out[vi] as usize;
            let a_hi = g.first_out[vi + 1] as usize;
            push_slice_range(&mut sc.ranges, g.arc_de, a_lo, a_hi, None, page);
            sc.active_nodes.push(v);
        }
    }
    let (c, b) = sc.flush();
    total_calls += c;
    total_bytes += b;
    if sc.budget_exhausted() {
        return (total_calls, total_bytes);
    }

    // Wave 3: `.tt` `loop_entries` + `.swmap` incident edge arrays (strictly
    // matching what `turns_from_allowed` / `car_junction` reads for this mode).
    let is_car = m.is_car();
    let busy_turns = m.has_busy_turns();
    let need_ways = is_car || busy_turns;
    sc.edges.clear();
    if cold.hier_or_tt && !sc.loop_idxs.is_empty() {
        for &idx in &sc.loop_idxs {
            let lo = v1.loop_first[idx] as usize;
            let hi = v1.loop_first[idx + 1] as usize;
            push_mapped_range(&mut sc.ranges, &v1.loop_entries, lo, hi, page);
        }
    }
    if cold.swmap && !sc.active_nodes.is_empty() {
        let n_nodes = g.n_nodes();
        sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
        sc.edges.retain(|&v| (v as usize) < n_nodes);
        for &v in &sc.active_nodes {
            let vi = v as usize;
            let a_lo = g.first_out[vi] as usize;
            let a_hi = g.first_out[vi + 1] as usize;
            let deg = a_hi - a_lo;
            if is_car {
                let is_junction = deg > 2;
                let has_signals = g.node_flags[vi] & u32::from(crate::kinds::N_SIGNALS) != 0;
                for &de in &g.arc_de[a_lo..a_hi] {
                    let e = (de >> 1) as usize;
                    if is_junction {
                        let de_base = e * 2;
                        push_slice_range(&mut sc.ranges, g.de_bearing, de_base, de_base + 2, None, page);
                    }
                    match g.layout {
                        GraphLayout::V5 { edges_hot, .. } => {
                            push_slice_range(&mut sc.ranges, edges_hot, e, e + 1, None, page);
                        }
                        GraphLayout::V4 {
                            edge_from,
                            edge_to,
                            edge_way,
                            edge_len,
                            ..
                        } => {
                            push_slice_range(&mut sc.ranges, edge_from, e, e + 1, None, page);
                            push_slice_range(&mut sc.ranges, edge_to, e, e + 1, None, page);
                            if is_junction {
                                push_slice_range(&mut sc.ranges, edge_way, e, e + 1, None, page);
                            }
                            if has_signals {
                                push_slice_range(&mut sc.ranges, edge_len, e, e + 1, None, page);
                            }
                        }
                    }
                    if is_junction {
                        sc.edges.push(e as u32);
                    }
                }
            } else {
                for &de in &g.arc_de[a_lo..a_hi] {
                    let e = (de >> 1) as usize;
                    push_edge_arrays(&mut sc.ranges, g, e, busy_turns, false, false, page);
                    if busy_turns {
                        sc.edges.push(e as u32);
                    }
                }
            }
        }
    }
    let (c, b) = sc.flush();
    total_calls += c;
    total_bytes += b;
    if sc.budget_exhausted() {
        return (total_calls, total_bytes);
    }

    // Wave 4: `.swmap` way tables (`ways_hot`/`ways`/`car_ways`) when turns read them.
    if cold.swmap && need_ways && !sc.edges.is_empty() {
        for &e_u32 in &sc.edges {
            let way = g.edge_way(e_u32 as usize) as usize;
            push_way_arrays(&mut sc.ranges, g, way, is_car, page);
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
    }

    (total_calls, total_bytes)
}

/// Prefetches the top 5 binary-search pivot levels of `tt.loop_nodes` (at most
/// 31 pages, deduplicated once per query via `advised_pages`) so `loops_at(z)`
/// binary searches avoid cascading cold faults.
#[inline]
fn push_loop_nodes_top_levels(ranges: &mut Vec<PageRange>, loop_nodes: &MappedSlice<u32>, page: usize) {
    let len = loop_nodes.len();
    if len == 0 {
        return;
    }
    for level in 0..5usize {
        let denom = 1usize << (level + 1);
        if denom > len {
            break;
        }
        let mut num = 1usize;
        while num < denom {
            let idx = (len * num) / denom;
            push_mapped_range(ranges, loop_nodes, idx, idx + 1, page);
            num += 2;
        }
    }
}

/// Fast port/bound pre-filter mirroring `step_unpack_shortcut`. Returns `true`
/// if candidate witness `z` has a `(a, _)` / `(_, b)` entry pair with
/// `w1 + w2 <= bound_w`, letting Wave C3 stop on the first matching witness
/// per shortcut without synchronously touching later candidates.
#[inline]
fn witness_matches_ports(tt: &TurnTable, z: u32, z_u_arc: u32, z_v_arc: u32, a: u16, b: u16, expected_w: f32) -> bool {
    let v1 = tt.v1().expect("witness_matches_ports is V1-only");
    let bound_w = f64::from(expected_w) * (1.0 + 1e-5) + 1e-5;
    let (off_u, cnt_u) = super::unpack::arc_entry_range_fast(tt, z, z_u_arc, false);
    let dn_ports = &*v1.down_ports;
    let dn_weights = &*v1.down_weights;
    let dn_wide = &*v1.down_wide;
    let mut min_w1 = f64::INFINITY;
    if dn_wide.is_empty() {
        if a >= 16 {
            return false;
        }
        let target = a as u8;
        for idx in off_u..off_u + cnt_u {
            if (dn_ports[idx] >> 4) == target {
                let w = f64::from(dn_weights[idx]);
                if w < min_w1 {
                    min_w1 = w;
                }
            }
        }
    } else {
        for idx in off_u..off_u + cnt_u {
            let (ea, _) = super::unpack_ports(dn_ports[idx], idx, dn_wide);
            if ea == a {
                let w = f64::from(dn_weights[idx]);
                if w < min_w1 {
                    min_w1 = w;
                }
            }
        }
    }
    if min_w1 > bound_w {
        return false;
    }
    let (off_v, cnt_v) = super::unpack::arc_entry_range_fast(tt, z, z_v_arc, true);
    let up_ports = &*v1.up_ports;
    let up_weights = &*v1.up_weights;
    let up_wide = &*v1.up_wide;
    if up_wide.is_empty() {
        if b >= 16 {
            return false;
        }
        let target = b as u8;
        for idx in off_v..off_v + cnt_v {
            if (up_ports[idx] & 0x0F) == target && min_w1 + f64::from(up_weights[idx]) <= bound_w {
                return true;
            }
        }
    } else {
        for idx in off_v..off_v + cnt_v {
            let (_, eb) = super::unpack_ports(up_ports[idx], idx, up_wide);
            if eb == b && min_w1 + f64::from(up_weights[idx]) <= bound_w {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Batched cold wavefront prefetching for shortcut unpacking
// ---------------------------------------------------------------------------

/// Prefetches `down.first`, `down.head`, `down.arc`, and the candidate
/// witness entries (`up_first`, `node_first`, `arc_len`, `ports`, `weights`,
/// `loop_*`, and matched `.swmap` node adjacency when `cold.swmap`) for all
/// tasks in the current unpack wavefront `tasks`.
pub(super) fn prefetch_unpack_wave(tt: &TurnTable, g: &Graph, m: &Metric, order: &[u32], cold: Coldness, tasks: &[UnpackTask], sc: &mut PrefetchScratch) {
    if !is_enabled() || !cold.any() || tasks.is_empty() || sc.budget_exhausted() {
        return;
    }
    let (Some(v1), Some(down)) = (tt.v1(), tt.down.as_deref()) else {
        return;
    };
    sc.ensure_session();
    let page = page_size();
    let h = &*tt.topology;
    let is_car = m.is_car();

    // Wave A: `down.first` for non-leaf shortcuts/turn-loops in this level,
    // plus direct-leaf `.swmap` edge arrays if `cold.swmap`.
    sc.ranges.clear();
    sc.edges.clear();
    let mut has_shortcuts = false;
    for task in tasks {
        match *task {
            UnpackTask::Shortcut(s) => {
                if s.first_de == s.last_de {
                    if cold.swmap {
                        let e = (s.first_de >> 1) as usize;
                        push_edge_arrays(&mut sc.ranges, g, e, true, is_car, true, page);
                        sc.edges.push(e as u32);
                    }
                } else {
                    has_shortcuts = true;
                    let lo = if s.upward { s.u } else { s.v } as usize;
                    let hi = if s.upward { s.v } else { s.u } as usize;
                    push_mapped_range(&mut sc.ranges, &down.first, lo, lo + 2, page);
                    push_mapped_range(&mut sc.ranges, &down.first, hi, hi + 2, page);
                }
            }
            UnpackTask::TurnLoop { z, .. } => {
                let zi = z as usize;
                push_mapped_range(&mut sc.ranges, &down.first, zi, zi + 2, page);
                push_mapped_range(&mut sc.ranges, &v1.loop_bits, zi >> 5, (zi >> 5) + 1, page);
                if cold.swmap {
                    let v = order[zi] as usize;
                    push_slice_range(&mut sc.ranges, g.first_out, v, v + 2, None, page);
                    push_slice_range(&mut sc.ranges, g.node_flags, v, v + 1, None, page);
                }
            }
            UnpackTask::EmitEdge(_)
            | UnpackTask::FinishCache { .. }
            | UnpackTask::ShortcutV2(_)
            | UnpackTask::TurnLoopV2 { .. }
            | UnpackTask::ShortcutV3(_)
            | UnpackTask::TurnLoopV3 { .. } => {}
        }
    }
    let _ = sc.flush();
    if sc.budget_exhausted() {
        return;
    }

    if !has_shortcuts {
        if cold.swmap && !sc.edges.is_empty() {
            for &e_u32 in &sc.edges {
                let way = g.edge_way(e_u32 as usize) as usize;
                push_way_arrays(&mut sc.ranges, g, way, is_car, page);
            }
            let _ = sc.flush();
        }
        return;
    }

    // Wave B: `down.head` + `down.arc` slices (and direct-leaf ways if any).
    for task in tasks {
        if let UnpackTask::Shortcut(s) = *task
            && s.first_de != s.last_de
        {
            let lo = if s.upward { s.u } else { s.v } as usize;
            let hi = if s.upward { s.v } else { s.u } as usize;
            let lo_a = down.first[lo] as usize;
            let lo_b = down.first[lo + 1] as usize;
            let hi_a = down.first[hi] as usize;
            let hi_b = down.first[hi + 1] as usize;
            if lo_a < lo_b {
                push_mapped_range(&mut sc.ranges, &down.head, lo_a, lo_b, page);
                push_mapped_range(&mut sc.ranges, &down.arc, lo_a, lo_b, page);
            }
            if hi_a < hi_b {
                push_mapped_range(&mut sc.ranges, &down.head, hi_a, hi_b, page);
                push_mapped_range(&mut sc.ranges, &down.arc, hi_a, hi_b, page);
            }
        }
    }
    if cold.swmap && !sc.edges.is_empty() {
        for &e_u32 in &sc.edges {
            let way = g.edge_way(e_u32 as usize) as usize;
            push_way_arrays(&mut sc.ranges, g, way, is_car, page);
        }
    }
    let _ = sc.flush();
    if sc.budget_exhausted() {
        return;
    }

    // Wave C1: intersect `down.head[lo]` & `down.head[hi]` descending to collect
    // up to `MAX_WITNESS_RAW_PROBES` common lower neighbors per shortcut,
    // prefetching their compact headers (`arc_len`, `up_first`, `node_first`,
    // `loop_bits`, `loop_nodes`, and `.swmap` `first_out`/`node_flags`).
    sc.unpack_witnesses.clear();
    for (task_idx, task) in tasks.iter().enumerate() {
        let UnpackTask::Shortcut(s) = *task else {
            continue;
        };
        if s.first_de == s.last_de {
            continue;
        }
        let lo = if s.upward { s.u } else { s.v };
        let hi = if s.upward { s.v } else { s.u };
        let lo_a = down.first[lo as usize] as usize;
        let lo_b = down.first[lo as usize + 1] as usize;
        let hi_a = down.first[hi as usize] as usize;
        let hi_b = down.first[hi as usize + 1] as usize;
        let lo_heads = &down.head[lo_a..lo_b];
        let lo_arcs = &down.arc[lo_a..lo_b];
        let hi_heads_all = &down.head[hi_a..hi_b];
        let hi_len = if !hi_heads_all.is_empty() && hi_heads_all[hi_heads_all.len() - 1] >= lo {
            hi_heads_all.partition_point(|&z| z < lo)
        } else {
            hi_heads_all.len()
        };
        let hi_heads = &hi_heads_all[..hi_len];
        let hi_arcs = &down.arc[hi_a..hi_a + hi_len];

        let mut i = lo_heads.len();
        let mut j = hi_heads.len();
        let mut found = 0usize;
        while i > 0 && j > 0 && found < MAX_WITNESS_RAW_PROBES {
            let zl = lo_heads[i - 1];
            let zh = hi_heads[j - 1];
            if zl != zh {
                if zl > zh {
                    i -= 1;
                    if i > 8 && i > j * 4 {
                        i = lo_heads[..i].partition_point(|&z| z <= zh);
                    }
                } else {
                    j -= 1;
                    if j > 8 && j > i * 4 {
                        j = hi_heads[..j].partition_point(|&z| z <= zl);
                    }
                }
                continue;
            }
            i -= 1;
            j -= 1;
            let (z_u_arc, z_v_arc) = if s.upward { (lo_arcs[i], hi_arcs[j]) } else { (hi_arcs[j], lo_arcs[i]) };
            sc.unpack_witnesses.push((task_idx as u32, zl, z_u_arc, z_v_arc));
            found += 1;
        }
    }

    if sc.unpack_witnesses.is_empty() {
        return;
    }

    let n_states = h.n_states().max(1);
    let has_loops = !v1.loop_nodes.is_empty();
    let m_arcs = v1.down_arc_len.len();
    if has_loops {
        push_loop_nodes_top_levels(&mut sc.ranges, &v1.loop_nodes, page);
    }
    for &(_, z, z_u_arc, z_v_arc) in &sc.unpack_witnesses {
        let zi = z as usize;
        let ua = z_u_arc as usize;
        let va = z_v_arc as usize;
        // Include a ±128-byte local window around `ua`/`va` so `arc_entry_range_fast`
        // sums `arc_len[z_first..z_end]` without extra faults in Wave C2.
        push_mapped_range(&mut sc.ranges, &v1.down_arc_len, ua.saturating_sub(128), (ua + 128).min(m_arcs), page);
        push_mapped_range(&mut sc.ranges, &v1.up_arc_len, va.saturating_sub(128), (va + 128).min(m_arcs), page);
        push_mapped_range(&mut sc.ranges, &h.up_first, zi, zi + 2, page);
        push_mapped_range(&mut sc.ranges, &v1.down_node_first, zi, zi + 2, page);
        push_mapped_range(&mut sc.ranges, &v1.up_node_first, zi, zi + 2, page);
        push_mapped_range(&mut sc.ranges, &v1.loop_bits, zi >> 5, (zi >> 5) + 1, page);
        if has_loops {
            let est = ((zi as u64 * v1.loop_nodes.len() as u64) / n_states as u64) as usize;
            let idx = est.min(v1.loop_nodes.len() - 1);
            push_mapped_range(&mut sc.ranges, &v1.loop_nodes, idx, idx + 1, page);
        }
    }
    let _ = sc.flush();
    if sc.budget_exhausted() {
        return;
    }

    // Wave C2: filter out empty (`len_u == 0 || len_v == 0`) arcs FIRST, retain
    // up to `MAX_WITNESS_NONEMPTY` non-empty candidates per shortcut, prefetch
    // their exact `[off..off+cnt]` `ports`/`weights`, AND prefetch `.swmap`
    // `first_out`/`node_flags` (and `loop_first`) ONLY for the top candidate
    // (`kept_for_task == 1`) per shortcut so we avoid 20x `.swmap` over-prefetch.
    let mut write = 0usize;
    let mut prev_task = u32::MAX;
    let mut kept_for_task = 0usize;
    let mut any_loop_cand = false;
    for read in 0..sc.unpack_witnesses.len() {
        let cand @ (task_idx, z, z_u_arc, z_v_arc) = sc.unpack_witnesses[read];
        if task_idx != prev_task {
            prev_task = task_idx;
            kept_for_task = 0;
        }
        if kept_for_task >= MAX_WITNESS_NONEMPTY {
            continue;
        }
        let ua = z_u_arc as usize;
        let va = z_v_arc as usize;
        if v1.down_arc_len[ua] == 0 || v1.up_arc_len[va] == 0 {
            continue;
        }
        sc.unpack_witnesses[write] = cand;
        write += 1;
        kept_for_task += 1;

        let (off_u, cnt_u) = super::unpack::arc_entry_range_fast(tt, z, z_u_arc, false);
        if cnt_u > 0 {
            push_mapped_range(&mut sc.ranges, &v1.down_ports, off_u, off_u + cnt_u, page);
            push_mapped_range(&mut sc.ranges, &v1.down_weights, off_u, off_u + cnt_u, page);
        }
        let (off_v, cnt_v) = super::unpack::arc_entry_range_fast(tt, z, z_v_arc, true);
        if cnt_v > 0 {
            push_mapped_range(&mut sc.ranges, &v1.up_ports, off_v, off_v + cnt_v, page);
            push_mapped_range(&mut sc.ranges, &v1.up_weights, off_v, off_v + cnt_v, page);
        }
        if has_loops && v1.has_loop(z) {
            any_loop_cand = true;
            if kept_for_task == 1
                && let Ok(idx) = v1.loop_nodes.binary_search(&z)
            {
                push_mapped_range(&mut sc.ranges, &v1.loop_first, idx, idx + 2, page);
            }
        }
        if cold.swmap && kept_for_task == 1 {
            let vi = order[z as usize] as usize;
            push_slice_range(&mut sc.ranges, g.first_out, vi, vi + 2, None, page);
            push_slice_range(&mut sc.ranges, g.node_flags, vi, vi + 1, None, page);
        }
    }
    sc.unpack_witnesses.truncate(write);
    let _ = sc.flush();
    if sc.budget_exhausted() {
        return;
    }

    // If `.swmap` is warm and no kept witness has a lower loop, `step_unpack_shortcut`
    // already has every cold page prefetched — skip Wave C3 completely!
    if !cold.swmap && !any_loop_cand {
        return;
    }

    // Wave C3: find the FIRST matching witness per shortcut (stopping early for
    // each `task_idx`, just like `step_unpack_shortcut`!) and prefetch ONLY its
    // `loop_entries` and `.swmap` `arc_de` (1 witness per shortcut, 1 wave).
    let mut matched_task = u32::MAX;
    for &(task_idx, z, z_u_arc, z_v_arc) in &sc.unpack_witnesses {
        if task_idx == matched_task {
            continue;
        }
        let UnpackTask::Shortcut(s) = tasks[task_idx as usize] else {
            continue;
        };
        if !witness_matches_ports(tt, z, z_u_arc, z_v_arc, s.a, s.b, s.expected_w) {
            continue;
        }
        matched_task = task_idx;
        if has_loops
            && v1.has_loop(z)
            && let Ok(idx) = v1.loop_nodes.binary_search(&z)
        {
            let lo = v1.loop_first[idx] as usize;
            let hi = v1.loop_first[idx + 1] as usize;
            push_mapped_range(&mut sc.ranges, &v1.loop_entries, lo, hi, page);
        }
        if cold.swmap {
            let vi = order[z as usize] as usize;
            let a_lo = g.first_out[vi] as usize;
            let a_hi = g.first_out[vi + 1] as usize;
            push_slice_range(&mut sc.ranges, g.arc_de, a_lo, a_hi, None, page);
        }
    }
    let _ = sc.flush();
}

// ===========================================================================
// SWTTCH02 Batched `MADV_WILLNEED` Prefetching (Climb, RPHAST, Wavefront Unpack)
// ===========================================================================

/// Probes `block_off`, `rec_rel`, and the first byte of `records[start]` for `pos`
/// WITHOUT dereferencing any slice before checking residency.
/// Returns `Some((is_cold, node_id_if_resident))` or `None` on syscall error.
#[inline]
fn probe_v2_record(probes: &mut ProbeSet, v2: &V2Data, pos: u32, tt_rel: bool) -> Option<(bool, Option<u32>)> {
    let p = pos as usize;
    if p >= v2.n {
        return Some((false, None));
    }
    let b = p >> V2_BLOCK_SHIFT;
    if !probes.probe_elem(&v2.block_off, b, tt_rel)? {
        return Some((true, None));
    }
    if !probes.probe_elem(&v2.rec_rel, p, tt_rel)? {
        return Some((true, None));
    }
    let Some((start, end)) = v2.record_range_checked(pos) else {
        return Some((false, None));
    };
    if start >= end {
        return Some((false, None));
    }
    if !probes.probe_elem(&v2.records, start, tt_rel)? {
        return Some((true, None));
    }
    let node_id = if start + 4 <= end {
        let nid = u32::from_le_bytes(v2.records[start..start + 4].try_into().unwrap());
        ((nid as usize) < v2.n).then_some(nid)
    } else {
        None
    };
    Some((false, node_id))
}

/// Checks whether a hot record `pos < hot_count` is already resident in core
/// (returns `false` under `FORCE_COLD`).
#[inline]
fn is_v2_hot_resident(v2: &V2Data, pos: u32) -> bool {
    if is_force_cold() || !v2.is_hot(pos) {
        return false;
    }
    if v2.mapping().is_none() {
        return true;
    }
    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let tt_rel = v2.records.mincore_reliable();
    matches!(probe_v2_record(&mut probes, v2, pos, tt_rel), Some((false, _)))
}

/// Zero-regression warm gate for `SWTTCH02` climbs (`Query::route_v2`,
/// `SharedForwardQuery`, `TurnTableRphastQuery`).
///
/// Probes ONLY the starting forward/backward seed record(s) (largest `pos`,
/// guaranteed to be read on iteration 1 of every warm climb) and `.swmap`
/// `node_flags` ONLY when that seed lies in the cold tail (`pos >= hot_count`).
fn probe_coldness_v2(v2: &V2Data, g: &Graph, fwd_pos: &[u32], bwd_pos: &[u32]) -> Coldness {
    if is_force_cold() {
        return Coldness { hier_or_tt: true, swmap: true };
    }
    let pf = fwd_pos.iter().copied().filter(|&p| p != NONE).max();
    let pb = bwd_pos.iter().copied().filter(|&p| p != NONE).max();
    if pf.is_none() && pb.is_none() {
        return Coldness::default();
    }

    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let mut cold = Coldness::default();
    let tt_mapped = v2.mapping().is_some();
    let tt_rel = v2.records.mincore_reliable();
    let sw_rel = g.mincore_reliable;

    let mut pf_node: Option<u32> = None;
    let mut pb_node: Option<u32> = None;

    if tt_mapped {
        if let Some(p) = pf {
            let Some((is_cold, nid)) = probe_v2_record(&mut probes, v2, p, tt_rel) else {
                return Coldness::default();
            };
            pf_node = nid;
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
        if !cold.hier_or_tt
            && let Some(p) = pb
            && Some(p) != pf
        {
            let Some((is_cold, nid)) = probe_v2_record(&mut probes, v2, p, tt_rel) else {
                return Coldness::default();
            };
            pb_node = nid;
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
    } else {
        pf_node = pf.and_then(|p| v2.record_node_id(p));
        pb_node = pb.and_then(|p| v2.record_node_id(p));
    }

    // Only cold-tail junctions (`pos >= hot_count`) read `.swmap` during the climb;
    // hot junctions embed `T^*_v` directly inside their record.
    if let Some(p) = pf
        && !v2.is_hot(p)
        && let Some(v) = pf_node
        && (v as usize) < g.n_nodes()
    {
        match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }
    if !cold.swmap
        && let Some(p) = pb
        && Some(p) != pf
        && !v2.is_hot(p)
        && let Some(v) = pb_node
        && (v as usize) < g.n_nodes()
    {
        match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }

    cold
}

/// Prefetches `.swmap` turn-evaluation arrays (`first_out`, `node_flags`, `arc_de`,
/// `de_bearing`, `edges_hot`/`ways_hot`/`car_ways`) strictly for cold-tail
/// junctions in `sc.active_nodes` (ZERO `.swmap` pages prefetched for hot nodes).
fn prefetch_cold_swmap_nodes(g: &Graph, m: &Metric, sc: &mut PrefetchScratch) -> (usize, usize) {
    if sc.active_nodes.is_empty() || sc.budget_exhausted() {
        return (0, 0);
    }
    let page = page_size();
    let mut total_calls = 0usize;
    let mut total_bytes = 0usize;

    // Wave 1: `first_out` + `node_flags`.
    let n_nodes = g.n_nodes();
    sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
    if sc.active_nodes.is_empty() {
        return (0, 0);
    }
    sc.ranges.clear();
    let n_nodes = g.n_nodes();
    sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
    sc.edges.retain(|&v| (v as usize) < n_nodes);
    for &v in &sc.active_nodes {
        let vi = v as usize;
        push_slice_range(&mut sc.ranges, g.first_out, vi, vi + 2, None, page);
        push_slice_range(&mut sc.ranges, g.node_flags, vi, vi + 1, None, page);
    }
    let (c, b) = sc.flush();
    total_calls += c;
    total_bytes += b;
    if sc.budget_exhausted() {
        return (total_calls, total_bytes);
    }

    // Wave 2: `arc_de`.
    let n_nodes = g.n_nodes();
    sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
    sc.edges.retain(|&v| (v as usize) < n_nodes);
    for &v in &sc.active_nodes {
        let vi = v as usize;
        let a_lo = g.first_out[vi] as usize;
        let a_hi = g.first_out[vi + 1] as usize;
        push_slice_range(&mut sc.ranges, g.arc_de, a_lo, a_hi, None, page);
    }
    let (c, b) = sc.flush();
    total_calls += c;
    total_bytes += b;
    if sc.budget_exhausted() {
        return (total_calls, total_bytes);
    }

    // Wave 3: incident edge arrays (`de_bearing`, `edges_hot`, etc.).
    let is_car = m.is_car();
    let busy_turns = m.has_busy_turns();
    let need_ways = is_car || busy_turns;
    sc.edges.clear();
    let n_nodes = g.n_nodes();
    sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
    sc.edges.retain(|&v| (v as usize) < n_nodes);
    for &v in &sc.active_nodes {
        let vi = v as usize;
        let a_lo = g.first_out[vi] as usize;
        let a_hi = g.first_out[vi + 1] as usize;
        let deg = a_hi - a_lo;
        if is_car {
            let is_junction = deg > 2;
            let has_signals = g.node_flags[vi] & u32::from(crate::kinds::N_SIGNALS) != 0;
            for &de in &g.arc_de[a_lo..a_hi] {
                let e = (de >> 1) as usize;
                if is_junction {
                    let de_base = e * 2;
                    push_slice_range(&mut sc.ranges, g.de_bearing, de_base, de_base + 2, None, page);
                }
                match g.layout {
                    GraphLayout::V5 { edges_hot, .. } => {
                        push_slice_range(&mut sc.ranges, edges_hot, e, e + 1, None, page);
                    }
                    GraphLayout::V4 {
                        edge_from,
                        edge_to,
                        edge_way,
                        edge_len,
                        ..
                    } => {
                        push_slice_range(&mut sc.ranges, edge_from, e, e + 1, None, page);
                        push_slice_range(&mut sc.ranges, edge_to, e, e + 1, None, page);
                        if is_junction {
                            push_slice_range(&mut sc.ranges, edge_way, e, e + 1, None, page);
                        }
                        if has_signals {
                            push_slice_range(&mut sc.ranges, edge_len, e, e + 1, None, page);
                        }
                    }
                }
                if is_junction {
                    sc.edges.push(e as u32);
                }
            }
        } else {
            for &de in &g.arc_de[a_lo..a_hi] {
                let e = (de >> 1) as usize;
                push_edge_arrays(&mut sc.ranges, g, e, busy_turns, false, false, page);
                if busy_turns {
                    sc.edges.push(e as u32);
                }
            }
        }
    }
    let (c, b) = sc.flush();
    total_calls += c;
    total_bytes += b;
    if sc.budget_exhausted() {
        return (total_calls, total_bytes);
    }

    // Wave 4: way tables (`ways_hot`/`ways`/`car_ways`) when turns inspect them.
    if need_ways && !sc.edges.is_empty() {
        for &e_u32 in &sc.edges {
            let way = g.edge_way(e_u32 as usize) as usize;
            push_way_arrays(&mut sc.ranges, g, way, is_car, page);
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
    }

    (total_calls, total_bytes)
}

/// Runs the `SWTTCH02` warm gate and, if cold, issues coalesced `MADV_WILLNEED`
/// waves along the cold tail (plus the hot upper climb ONLY when the hot prefix
/// itself is non-resident).
///
/// - **Warm cache:** returns immediately with 0 allocations and 0 syscalls.
/// - **Hot-Prefix-Resident:** prefetches ONLY the contiguous cold-tail window +
///   cold-tail `.swmap` turn pages — ZERO `.hier` `parent` reads, ZERO hot `.tt`
///   syscalls, ZERO hot `.swmap` pages!
/// - **Full-Cold (unpinned):** prefetches the cold-tail window + ALL hot climb
///   records in parallel + cold-tail `.swmap` turn pages (still ZERO hot `.swmap`!).
pub(super) fn prefetch_climb_v2(
    tt: &TurnTable,
    v2: &V2Data,
    g: &Graph,
    m: &Metric,
    fwd_pos: &[u32],
    bwd_pos: &[u32],
    sc: &mut PrefetchScratch,
) -> PrefetchReport {
    if !is_enabled() || sc.budget_exhausted() {
        return PrefetchReport::default();
    }
    let cold = probe_coldness_v2(v2, g, fwd_pos, bwd_pos);
    if !cold.any() {
        return PrefetchReport::default();
    }
    sc.ensure_session();
    if sc.budget_exhausted() {
        return PrefetchReport { cold, calls: 0, bytes: 0 };
    }

    let page = page_size();
    let mut total_calls = 0usize;
    let mut total_bytes = 0usize;
    let hot_count = v2.hot_count as u32;
    let window = v2.hot_min.min(512);

    // Wave 0a & 0b: prefetch the contiguous `< hot_min` cold-tail window around each cold seed
    // so walking `record_parent_pos` up to the hot boundary takes batched I/O instead of faults.
    if cold.hier_or_tt {
        sc.ranges.clear();
        for &p in fwd_pos.iter().chain(bwd_pos.iter()) {
            if p == NONE || (p as usize) >= v2.n || v2.is_hot(p) {
                continue;
            }
            let lo = p.saturating_sub(window).max(hot_count) as usize;
            let hi = (p as usize + 1).min(v2.n);
            push_mapped_range(&mut sc.ranges, &v2.block_off, lo >> V2_BLOCK_SHIFT, ((hi - 1) >> V2_BLOCK_SHIFT) + 2, page);
            push_mapped_range(&mut sc.ranges, &v2.rec_rel, lo, hi, page);
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }

        // Clamp per-seed cold record readahead window to 64 KiB.
        const MAX_COLD_WINDOW_BYTES: usize = 64 * 1024;
        for &p in fwd_pos.iter().chain(bwd_pos.iter()) {
            if p == NONE || (p as usize) >= v2.n || v2.is_hot(p) {
                continue;
            }
            let lo_pos = p.saturating_sub(window).max(hot_count);
            if let (Some((lo_s, _)), Some((_, hi_e))) = (v2.record_range_checked(lo_pos), v2.record_range_checked(p))
                && lo_s < hi_e
            {
                let start = hi_e.saturating_sub(MAX_COLD_WINDOW_BYTES).max(lo_s);
                push_mapped_range(&mut sc.ranges, &v2.records, start, hi_e, page);
            }
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }
    }

    // Walk cold tail via `record_parent_pos` up to the hot boundary, collecting:
    // - cold-tail `node_id`s into `sc.active_nodes` (for `.swmap` turn prefetch)
    // - first hot ancestor reached by forward/backward seeds.
    sc.active_nodes.clear();
    let mut hot_fwd: [u32; 8] = [NONE; 8];
    let mut hot_bwd: [u32; 8] = [NONE; 8];
    let mut n_hf = 0usize;
    let mut n_hb = 0usize;

    let mut walk_cold_seed = |seed: u32, is_fwd: bool| {
        let mut cur = seed;
        let mut hops = 0usize;
        while cur != NONE && (cur as usize) < v2.n && !v2.is_hot(cur) && hops < 256 {
            hops += 1;
            if let Some(nid) = v2.record_node_id(cur)
                && !sc.active_nodes.contains(&nid)
            {
                sc.active_nodes.push(nid);
            }
            match v2.record_parent_pos(cur) {
                Some(par) if par == NONE || par < cur => cur = par,
                _ => break,
            }
        }
        if cur != NONE && v2.is_hot(cur) {
            if is_fwd {
                if n_hf < hot_fwd.len() && !hot_fwd[..n_hf].contains(&cur) {
                    hot_fwd[n_hf] = cur;
                    n_hf += 1;
                }
            } else if n_hb < hot_bwd.len() && !hot_bwd[..n_hb].contains(&cur) {
                hot_bwd[n_hb] = cur;
                n_hb += 1;
            }
        }
    };

    for &p in fwd_pos {
        if p != NONE {
            walk_cold_seed(p, true);
        }
    }
    for &p in bwd_pos {
        if p != NONE {
            walk_cold_seed(p, false);
        }
    }

    // Probe residency of the first hot ancestor: when pinned (`sidewinder pin`),
    // skip hot climb prefetching AND `.hier` `parent` reads completely!
    let first_hot = if n_hf > 0 {
        Some(hot_fwd[0])
    } else if n_hb > 0 {
        Some(hot_bwd[0])
    } else {
        None
    };
    let hot_needs_prefetch = cold.hier_or_tt && first_hot.is_some_and(|hp| !is_v2_hot_resident(v2, hp));

    if hot_needs_prefetch {
        let h = &*tt.topology;
        let mut hf_ranks = [NONE; 8];
        let mut hb_ranks = [NONE; 8];
        for i in 0..n_hf {
            if let Some(nid) = v2.record_node_id(hot_fwd[i])
                && (nid as usize) < h.rank.len()
            {
                hf_ranks[i] = h.rank[nid as usize];
            }
        }
        for i in 0..n_hb {
            if let Some(nid) = v2.record_node_id(hot_bwd[i])
                && (nid as usize) < h.rank.len()
            {
                hb_ranks[i] = h.rank[nid as usize];
            }
        }
        let _ = collect_climb_ranks(&h.parent, &hf_ranks[..n_hf], &hb_ranks[..n_hb], &mut sc.ranks);
        if !sc.ranks.is_empty() {
            // Convert collected hot ranks -> `pos` in place.
            for (r, _) in &mut sc.ranks {
                *r = v2.rank_to_pos(*r);
            }
            // Wave 1: `block_off` + `rec_rel` for hot climb positions.
            sc.ranges.clear();
            for &(pos, _) in &sc.ranks {
                let p = pos as usize;
                push_mapped_range(&mut sc.ranges, &v2.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
                push_mapped_range(&mut sc.ranges, &v2.rec_rel, p, p + 1, page);
            }
            let (c, b) = sc.flush();
            total_calls += c;
            total_bytes += b;
            if sc.budget_exhausted() {
                return PrefetchReport {
                    cold,
                    calls: total_calls,
                    bytes: total_bytes,
                };
            }

            // Wave 2: `records[start..end]` for hot climb positions (in parallel!).
            for &(pos, _) in &sc.ranks {
                if let Some((start, end)) = v2.record_range_checked(pos) {
                    push_mapped_range(&mut sc.ranges, &v2.records, start, end, page);
                }
            }
            let (c, b) = sc.flush();
            total_calls += c;
            total_bytes += b;
            if sc.budget_exhausted() {
                return PrefetchReport {
                    cold,
                    calls: total_calls,
                    bytes: total_bytes,
                };
            }
        }
    }

    // Cold-tail `.swmap` turn pages ONLY (ZERO `.swmap` pages prefetched for hot nodes!).
    if cold.swmap && !sc.active_nodes.is_empty() {
        let (c, b) = prefetch_cold_swmap_nodes(g, m, sc);
        total_calls += c;
        total_bytes += b;
    }

    PrefetchReport {
        cold,
        calls: total_calls,
        bytes: total_bytes,
    }
}

/// Prefetches `SWTTCH02` records (and cold-tail `.swmap` turn pages) for an
/// ascending `positions` list in `TurnTableTargetSelection::new_v2`.
pub(super) fn prefetch_target_selection_v2(v2: &V2Data, g: &Graph, m: &Metric, positions: &[u32]) -> PrefetchReport {
    if !is_enabled() || positions.is_empty() {
        return PrefetchReport::default();
    }
    let len = positions.len();
    let samples = [positions[0], positions[len / 3], positions[(len * 2) / 3], positions[len - 1]];
    let cold = if is_force_cold() {
        Coldness { hier_or_tt: true, swmap: true }
    } else {
        let page = page_size();
        let mut probes = ProbeSet::new(page);
        let mut c = Coldness::default();
        let tt_mapped = v2.mapping().is_some();
        let tt_rel = v2.records.mincore_reliable();
        let sw_rel = g.mincore_reliable;
        for &p in &samples {
            if p == NONE || (p as usize) >= v2.n {
                continue;
            }
            let nid = if tt_mapped && !c.hier_or_tt {
                let Some((is_cold, n)) = probe_v2_record(&mut probes, v2, p, tt_rel) else {
                    return PrefetchReport::default();
                };
                if is_cold {
                    c.hier_or_tt = true;
                }
                n
            } else {
                v2.record_node_id(p)
            };
            if !c.swmap
                && !v2.is_hot(p)
                && let Some(v) = nid
                && (v as usize) < g.n_nodes()
            {
                match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
                    Some(false) => c.swmap = true,
                    None => return PrefetchReport::default(),
                    Some(true) => {}
                }
            }
            if c.hier_or_tt && c.swmap {
                break;
            }
        }
        c
    };
    if !cold.any() {
        return PrefetchReport::default();
    }

    let mut sc = PrefetchScratch::default();
    sc.ensure_session();
    if sc.budget_exhausted() {
        return PrefetchReport { cold, calls: 0, bytes: 0 };
    }

    let page = page_size();
    let mut total_calls = 0usize;
    let mut total_bytes = 0usize;
    let hot_resident = v2.is_hot(positions[0]) && is_v2_hot_resident(v2, positions[0]);
    let slice = if positions.len() > MAX_RANKS_UNIDIR {
        &positions[positions.len() - MAX_RANKS_UNIDIR..]
    } else {
        positions
    };

    if cold.hier_or_tt {
        sc.ranges.clear();
        for &pos in slice {
            if hot_resident && v2.is_hot(pos) {
                continue;
            }
            let p = pos as usize;
            push_mapped_range(&mut sc.ranges, &v2.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
            push_mapped_range(&mut sc.ranges, &v2.rec_rel, p, p + 1, page);
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }

        for &pos in slice {
            if hot_resident && v2.is_hot(pos) {
                continue;
            }
            if let Some((start, end)) = v2.record_range_checked(pos) {
                push_mapped_range(&mut sc.ranges, &v2.records, start, end, page);
            }
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }
    }

    if cold.swmap {
        sc.active_nodes.clear();
        for &pos in slice {
            if !v2.is_hot(pos)
                && let Some(nid) = v2.record_node_id(pos)
            {
                sc.active_nodes.push(nid);
            }
        }
        let (c, b) = prefetch_cold_swmap_nodes(g, m, &mut sc);
        total_calls += c;
        total_bytes += b;
    }

    PrefetchReport {
        cold,
        calls: total_calls,
        bytes: total_bytes,
    }
}

/// Independent warm gate before `SWTTCH02` shortcut unpacking (called only when
/// the climb tested warm, e.g. hot-prefix-resident or warm-ends / cold-middle).
pub(super) fn probe_unpack_coldness_v2(v2: &V2Data, g: &Graph, stack: &[UnpackTask]) -> Coldness {
    if !is_enabled() || stack.is_empty() {
        return Coldness::default();
    }
    if is_force_cold() {
        return Coldness { hier_or_tt: true, swmap: true };
    }

    let mut non_leaf = [None; 2];
    let mut direct_u: Option<u32> = None;
    let mid = stack.len() / 2;
    for offset in 0..stack.len() {
        let idx = if offset % 2 == 0 {
            mid.saturating_add(offset / 2)
        } else {
            mid.saturating_sub(offset / 2 + 1)
        };
        let Some(&task) = stack.get(idx) else { continue };
        if let UnpackTask::ShortcutV2(s) = task {
            if s.mid_pos == NONE {
                if direct_u.is_none() {
                    direct_u = Some(s.u_pos);
                }
            } else if non_leaf[0].is_none() {
                non_leaf[0] = Some(s.mid_pos);
            } else if non_leaf[1].is_none() {
                non_leaf[1] = Some(s.mid_pos);
                if direct_u.is_some() {
                    break;
                }
            }
        }
    }

    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let mut cold = Coldness::default();
    let tt_mapped = v2.mapping().is_some();
    let tt_rel = v2.records.mincore_reliable();
    let sw_rel = g.mincore_reliable;

    for mid_pos in non_leaf.into_iter().flatten() {
        let nid = if tt_mapped && !cold.hier_or_tt {
            let Some((is_cold, n)) = probe_v2_record(&mut probes, v2, mid_pos, tt_rel) else {
                return Coldness::default();
            };
            if is_cold {
                cold.hier_or_tt = true;
            }
            n
        } else {
            v2.record_node_id(mid_pos)
        };
        if !cold.swmap
            && !v2.is_hot(mid_pos)
            && let Some(v) = nid
            && (v as usize) < g.n_nodes()
        {
            match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
                Some(false) => cold.swmap = true,
                None => return Coldness::default(),
                Some(true) => {}
            }
        }
    }

    if let Some(u_pos) = direct_u {
        let nid = if tt_mapped && !cold.hier_or_tt {
            let Some((is_cold, n)) = probe_v2_record(&mut probes, v2, u_pos, tt_rel) else {
                return Coldness::default();
            };
            if is_cold {
                cold.hier_or_tt = true;
            }
            n
        } else {
            v2.record_node_id(u_pos)
        };
        if !cold.swmap
            && let Some(v) = nid
            && (v as usize) < g.n_nodes()
        {
            match probes.probe_elem(g.first_out, v as usize, sw_rel) {
                Some(false) => cold.swmap = true,
                None => return Coldness::default(),
                Some(true) => {}
            }
        }
    }

    cold
}

/// Exact `SWTTCH02` wavefront unpack prefetch: every non-direct shortcut already
/// knows its exact witness `mid_pos`, so Wave A/B prefetches `records[mid_pos]`
/// directly with ZERO `.hier` `down_*` reads and ZERO `.swmap` reads on hot witnesses.
pub(super) fn prefetch_unpack_wave_v2(v2: &V2Data, g: &Graph, m: &Metric, cold: Coldness, tasks: &[UnpackTask], sc: &mut PrefetchScratch) {
    if !is_enabled() || !cold.any() || tasks.is_empty() || sc.budget_exhausted() {
        return;
    }
    sc.ensure_session();
    let page = page_size();

    // Check once whether the hot prefix is resident so pinned hot `mid_pos`
    // targets skip redundant `madvise` syscalls.
    let first_hot_target = tasks.iter().find_map(|&t| match t {
        UnpackTask::ShortcutV2(s) if s.mid_pos != NONE && v2.is_hot(s.mid_pos) => Some(s.mid_pos),
        UnpackTask::TurnLoopV2 { z_pos, .. } if v2.is_hot(z_pos) => Some(z_pos),
        _ => None,
    });
    let hot_resident = first_hot_target.is_some_and(|hp| is_v2_hot_resident(v2, hp));

    // Wave A: `block_off` + `rec_rel` for every target record in this wave.
    sc.ranges.clear();
    let mut any_tt = false;
    let mut any_loop = false;
    for &task in tasks {
        match task {
            UnpackTask::ShortcutV2(s) => {
                let target = if s.mid_pos != NONE { s.mid_pos } else { s.u_pos };
                if (target as usize) < v2.n && !(hot_resident && v2.is_hot(target)) {
                    let p = target as usize;
                    push_mapped_range(&mut sc.ranges, &v2.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
                    push_mapped_range(&mut sc.ranges, &v2.rec_rel, p, p + 1, page);
                    any_tt = true;
                }
            }
            UnpackTask::TurnLoopV2 { z_pos, .. } => {
                any_loop = true;
                if (z_pos as usize) < v2.n && !(hot_resident && v2.is_hot(z_pos)) {
                    let p = z_pos as usize;
                    push_mapped_range(&mut sc.ranges, &v2.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
                    push_mapped_range(&mut sc.ranges, &v2.rec_rel, p, p + 1, page);
                    any_tt = true;
                }
            }
            _ => {}
        }
    }
    if any_tt {
        let _ = sc.flush();
        if sc.budget_exhausted() {
            return;
        }

        // Wave B: `records[start..end]` for every target record in this wave.
        for &task in tasks {
            match task {
                UnpackTask::ShortcutV2(s) => {
                    let target = if s.mid_pos != NONE { s.mid_pos } else { s.u_pos };
                    if (target as usize) < v2.n
                        && !(hot_resident && v2.is_hot(target))
                        && let Some((start, end)) = v2.record_range_checked(target)
                    {
                        let end = if s.mid_pos == NONE { (start + 4).min(end) } else { end };
                        push_mapped_range(&mut sc.ranges, &v2.records, start, end, page);
                    }
                }
                UnpackTask::TurnLoopV2 { z_pos, .. } => {
                    if (z_pos as usize) < v2.n
                        && !(hot_resident && v2.is_hot(z_pos))
                        && let Some((start, end)) = v2.record_range_checked(z_pos)
                    {
                        push_mapped_range(&mut sc.ranges, &v2.records, start, end, page);
                    }
                }
                _ => {}
            }
        }
        let _ = sc.flush();
        if sc.budget_exhausted() {
            return;
        }
    }

    if !cold.swmap && !any_loop {
        return;
    }

    // Wave C & D: `.swmap` adjacency (`first_out`, `node_flags`, `arc_de`) strictly
    // for cold witnesses (`mid_pos >= hot_count`), direct leaves (`mid_pos == NONE`),
    // and loop junctions — ZERO `.swmap` pages touched for hot non-loop witnesses!
    sc.active_nodes.clear();
    sc.edges.clear(); // reuses `sc.edges` to hold direct-leaf `node_u`s cleanly
    for &task in tasks {
        match task {
            UnpackTask::ShortcutV2(s) => {
                if s.mid_pos == NONE {
                    if cold.swmap
                        && let Some(nu) = v2.record_node_id(s.u_pos)
                    {
                        sc.edges.push(nu);
                    }
                } else if cold.swmap
                    && !v2.is_hot(s.mid_pos)
                    && let Some(nz) = v2.record_node_id(s.mid_pos)
                {
                    sc.active_nodes.push(nz);
                }
            }
            UnpackTask::TurnLoopV2 { z_pos, .. } => {
                if cold.swmap
                    && let Some(nz) = v2.record_node_id(z_pos)
                {
                    sc.active_nodes.push(nz);
                }
                // Prefetch hot `loop_wits` witness records directly when present.
                if v2.is_hot(z_pos)
                    && let Some(rec_z) = v2.hot_climb(z_pos)
                    && let Some(tail) = rec_z.unpack_tail()
                {
                    for &w_pos in tail.loop_wits {
                        if !(hot_resident && v2.is_hot(w_pos))
                            && let Some((start, end)) = v2.record_range_checked(w_pos)
                        {
                            push_mapped_range(&mut sc.ranges, &v2.records, start, end, page);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let n_nodes = g.n_nodes();
    sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
    sc.edges.retain(|&v| (v as usize) < n_nodes);
    for &v in &sc.active_nodes {
        let vi = v as usize;
        push_slice_range(&mut sc.ranges, g.first_out, vi, vi + 2, None, page);
        push_slice_range(&mut sc.ranges, g.node_flags, vi, vi + 1, None, page);
    }
    for &v in &sc.edges {
        let vi = v as usize;
        push_slice_range(&mut sc.ranges, g.first_out, vi, vi + 2, None, page);
    }
    let _ = sc.flush();
    if sc.budget_exhausted() {
        return;
    }

    if cold.swmap {
        for &v in &sc.edges {
            let vi = v as usize;
            let a_lo = g.first_out[vi] as usize;
            let a_hi = g.first_out[vi + 1] as usize;
            push_slice_range(&mut sc.ranges, g.arc_de, a_lo, a_hi, None, page);
        }
        let n_nodes = g.n_nodes();
        sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
        sc.edges.retain(|&v| (v as usize) < n_nodes);
        for &v in &sc.active_nodes {
            let vi = v as usize;
            let a_lo = g.first_out[vi] as usize;
            let a_hi = g.first_out[vi + 1] as usize;
            push_slice_range(&mut sc.ranges, g.arc_de, a_lo, a_hi, None, page);
        }
        let _ = sc.flush();
        let _ = m;
    }
}

// ===========================================================================
// SWTTCH03 Batched `MADV_WILLNEED` Prefetching (Climb, RPHAST, Wavefront Unpack)
// ===========================================================================

/// Probes `block_off`, `rec_rel`, and the first byte of `records[start]` for `pos`
/// WITHOUT dereferencing any slice before checking residency.
#[inline]
fn probe_v3_record(probes: &mut ProbeSet, v3: &V3Data, pos: u32, tt_rel: bool) -> Option<(bool, Option<u32>)> {
    let p = pos as usize;
    if p >= v3.n {
        return Some((false, None));
    }
    let b = p >> V2_BLOCK_SHIFT;
    if !probes.probe_elem(&v3.block_off, b, tt_rel)? {
        return Some((true, None));
    }
    if !probes.probe_elem(&v3.rec_rel, p, tt_rel)? {
        return Some((true, None));
    }
    let Some((start, end)) = v3.record_range_checked(pos) else {
        return Some((false, None));
    };
    if start >= end {
        return Some((false, None));
    }
    if !probes.probe_elem(&v3.records, start, tt_rel)? {
        return Some((true, None));
    }
    let node_id = if start + 4 <= end {
        let nid = u32::from_le_bytes(v3.records[start..start + 4].try_into().unwrap());
        ((nid as usize) < v3.n).then_some(nid)
    } else {
        None
    };
    Some((false, node_id))
}

#[inline]
fn is_v3_hot_resident(v3: &V3Data, pos: u32) -> bool {
    if is_force_cold() || !v3.is_hot(pos) {
        return false;
    }
    if v3.mapping().is_none() {
        return true;
    }
    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let tt_rel = v3.records.mincore_reliable();
    matches!(probe_v3_record(&mut probes, v3, pos, tt_rel), Some((false, _)))
}

fn probe_coldness_v3(v3: &V3Data, g: &Graph, fwd_pos: &[u32], bwd_pos: &[u32]) -> Coldness {
    if is_force_cold() {
        return Coldness { hier_or_tt: true, swmap: true };
    }
    let pf = fwd_pos.iter().copied().filter(|&p| p != NONE).max();
    let pb = bwd_pos.iter().copied().filter(|&p| p != NONE).max();
    if pf.is_none() && pb.is_none() {
        return Coldness::default();
    }

    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let mut cold = Coldness::default();
    let tt_mapped = v3.mapping().is_some();
    let tt_rel = v3.records.mincore_reliable();
    let sw_rel = g.mincore_reliable;

    let mut pf_node: Option<u32> = None;
    let mut pb_node: Option<u32> = None;

    if tt_mapped {
        if let Some(p) = pf {
            let Some((is_cold, nid)) = probe_v3_record(&mut probes, v3, p, tt_rel) else {
                return Coldness::default();
            };
            pf_node = nid;
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
        if !cold.hier_or_tt
            && let Some(p) = pb
            && Some(p) != pf
        {
            let Some((is_cold, nid)) = probe_v3_record(&mut probes, v3, p, tt_rel) else {
                return Coldness::default();
            };
            pb_node = nid;
            if is_cold {
                cold.hier_or_tt = true;
            }
        }
    } else {
        pf_node = pf.and_then(|p| v3.record_node_id(p));
        pb_node = pb.and_then(|p| v3.record_node_id(p));
    }

    if let Some(p) = pf
        && !v3.is_hot(p)
        && let Some(v) = pf_node
        && (v as usize) < g.n_nodes()
    {
        match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }
    if !cold.swmap
        && let Some(p) = pb
        && Some(p) != pf
        && !v3.is_hot(p)
        && let Some(v) = pb_node
        && (v as usize) < g.n_nodes()
    {
        match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
            Some(false) => cold.swmap = true,
            None => return Coldness::default(),
            Some(true) => {}
        }
    }

    cold
}

/// Runs the `SWTTCH03` warm gate and, if cold, issues coalesced `MADV_WILLNEED`
/// waves along the cold tail (plus the hot upper climb ONLY when the hot prefix
/// itself is non-resident), mirroring [`prefetch_climb_v2`].
pub(super) fn prefetch_climb_v3(
    tt: &TurnTable,
    v3: &V3Data,
    g: &Graph,
    m: &Metric,
    fwd_pos: &[u32],
    bwd_pos: &[u32],
    sc: &mut PrefetchScratch,
) -> PrefetchReport {
    if !is_enabled() || sc.budget_exhausted() {
        return PrefetchReport::default();
    }
    let cold = probe_coldness_v3(v3, g, fwd_pos, bwd_pos);
    if !cold.any() {
        return PrefetchReport::default();
    }
    sc.ensure_session();
    if sc.budget_exhausted() {
        return PrefetchReport { cold, calls: 0, bytes: 0 };
    }

    let page = page_size();
    let mut total_calls = 0usize;
    let mut total_bytes = 0usize;
    let hot_count = v3.hot_count as u32;
    let window = v3.hot_min.min(512);

    if cold.hier_or_tt {
        sc.ranges.clear();
        for &p in fwd_pos.iter().chain(bwd_pos.iter()) {
            if p == NONE || (p as usize) >= v3.n || v3.is_hot(p) {
                continue;
            }
            let lo = p.saturating_sub(window).max(hot_count) as usize;
            let hi = (p as usize + 1).min(v3.n);
            push_mapped_range(&mut sc.ranges, &v3.block_off, lo >> V2_BLOCK_SHIFT, ((hi - 1) >> V2_BLOCK_SHIFT) + 2, page);
            push_mapped_range(&mut sc.ranges, &v3.rec_rel, lo, hi, page);
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }

        const MAX_COLD_WINDOW_BYTES: usize = 64 * 1024;
        for &p in fwd_pos.iter().chain(bwd_pos.iter()) {
            if p == NONE || (p as usize) >= v3.n || v3.is_hot(p) {
                continue;
            }
            let lo_pos = p.saturating_sub(window).max(hot_count);
            if let (Some((lo_s, _)), Some((_, hi_e))) = (v3.record_range_checked(lo_pos), v3.record_range_checked(p))
                && lo_s < hi_e
            {
                let start = hi_e.saturating_sub(MAX_COLD_WINDOW_BYTES).max(lo_s);
                push_mapped_range(&mut sc.ranges, &v3.records, start, hi_e, page);
            }
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }
    }

    sc.active_nodes.clear();
    let mut hot_fwd: [u32; 8] = [NONE; 8];
    let mut hot_bwd: [u32; 8] = [NONE; 8];
    let mut n_hf = 0usize;
    let mut n_hb = 0usize;

    let mut walk_cold_seed = |seed: u32, is_fwd: bool| {
        let mut cur = seed;
        let mut hops = 0usize;
        while cur != NONE && (cur as usize) < v3.n && !v3.is_hot(cur) && hops < 256 {
            hops += 1;
            if let Some(nid) = v3.record_node_id(cur)
                && !sc.active_nodes.contains(&nid)
            {
                sc.active_nodes.push(nid);
            }
            match v3.record_parent_pos(cur) {
                Some(par) if par == NONE || par < cur => cur = par,
                _ => break,
            }
        }
        if cur != NONE && v3.is_hot(cur) {
            if is_fwd {
                if n_hf < hot_fwd.len() && !hot_fwd[..n_hf].contains(&cur) {
                    hot_fwd[n_hf] = cur;
                    n_hf += 1;
                }
            } else if n_hb < hot_bwd.len() && !hot_bwd[..n_hb].contains(&cur) {
                hot_bwd[n_hb] = cur;
                n_hb += 1;
            }
        }
    };

    for &p in fwd_pos {
        if p != NONE {
            walk_cold_seed(p, true);
        }
    }
    for &p in bwd_pos {
        if p != NONE {
            walk_cold_seed(p, false);
        }
    }

    let first_hot = if n_hf > 0 {
        Some(hot_fwd[0])
    } else if n_hb > 0 {
        Some(hot_bwd[0])
    } else {
        None
    };
    let hot_needs_prefetch = cold.hier_or_tt && first_hot.is_some_and(|hp| !is_v3_hot_resident(v3, hp));

    if hot_needs_prefetch {
        let h = &*tt.topology;
        let mut hf_ranks = [NONE; 8];
        let mut hb_ranks = [NONE; 8];
        for i in 0..n_hf {
            if let Some(nid) = v3.record_node_id(hot_fwd[i])
                && (nid as usize) < h.rank.len()
            {
                hf_ranks[i] = h.rank[nid as usize];
            }
        }
        for i in 0..n_hb {
            if let Some(nid) = v3.record_node_id(hot_bwd[i])
                && (nid as usize) < h.rank.len()
            {
                hb_ranks[i] = h.rank[nid as usize];
            }
        }
        let _ = collect_climb_ranks(&h.parent, &hf_ranks[..n_hf], &hb_ranks[..n_hb], &mut sc.ranks);
        if !sc.ranks.is_empty() {
            for (r, _) in &mut sc.ranks {
                *r = v3.rank_to_pos_checked(*r).unwrap_or(NONE);
            }
            sc.ranges.clear();
            for &(pos, _) in &sc.ranks {
                if (pos as usize) >= v3.n {
                    continue;
                }
                let p = pos as usize;
                push_mapped_range(&mut sc.ranges, &v3.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
                push_mapped_range(&mut sc.ranges, &v3.rec_rel, p, p + 1, page);
            }
            let (c, b) = sc.flush();
            total_calls += c;
            total_bytes += b;
            if sc.budget_exhausted() {
                return PrefetchReport {
                    cold,
                    calls: total_calls,
                    bytes: total_bytes,
                };
            }

            for &(pos, _) in &sc.ranks {
                if let Some((start, end)) = v3.record_range_checked(pos) {
                    push_mapped_range(&mut sc.ranges, &v3.records, start, end, page);
                }
            }
            let (c, b) = sc.flush();
            total_calls += c;
            total_bytes += b;
            if sc.budget_exhausted() {
                return PrefetchReport {
                    cold,
                    calls: total_calls,
                    bytes: total_bytes,
                };
            }
        }
    }

    if cold.swmap && !sc.active_nodes.is_empty() {
        let (c, b) = prefetch_cold_swmap_nodes(g, m, sc);
        total_calls += c;
        total_bytes += b;
    }

    PrefetchReport {
        cold,
        calls: total_calls,
        bytes: total_bytes,
    }
}

/// Prefetches `SWTTCH03` records (and cold-tail `.swmap` turn pages) for an
/// ascending `positions` list in `TurnTableTargetSelection::new_v3`.
pub(super) fn prefetch_target_selection_v3(v3: &V3Data, g: &Graph, m: &Metric, positions: &[u32]) -> PrefetchReport {
    if !is_enabled() || positions.is_empty() {
        return PrefetchReport::default();
    }
    let len = positions.len();
    let samples = [positions[0], positions[len / 3], positions[(len * 2) / 3], positions[len - 1]];
    let cold = if is_force_cold() {
        Coldness { hier_or_tt: true, swmap: true }
    } else {
        let page = page_size();
        let mut probes = ProbeSet::new(page);
        let mut c = Coldness::default();
        let tt_mapped = v3.mapping().is_some();
        let tt_rel = v3.records.mincore_reliable();
        let sw_rel = g.mincore_reliable;
        for &p in &samples {
            if p == NONE || (p as usize) >= v3.n {
                continue;
            }
            let nid = if tt_mapped && !c.hier_or_tt {
                let Some((is_cold, n)) = probe_v3_record(&mut probes, v3, p, tt_rel) else {
                    return PrefetchReport::default();
                };
                if is_cold {
                    c.hier_or_tt = true;
                }
                n
            } else {
                v3.record_node_id(p)
            };
            if !c.swmap
                && !v3.is_hot(p)
                && let Some(v) = nid
                && (v as usize) < g.n_nodes()
            {
                match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
                    Some(false) => c.swmap = true,
                    None => return PrefetchReport::default(),
                    Some(true) => {}
                }
            }
            if c.hier_or_tt && c.swmap {
                break;
            }
        }
        c
    };
    if !cold.any() {
        return PrefetchReport::default();
    }

    let mut sc = PrefetchScratch::default();
    sc.ensure_session();
    if sc.budget_exhausted() {
        return PrefetchReport { cold, calls: 0, bytes: 0 };
    }

    let page = page_size();
    let mut total_calls = 0usize;
    let mut total_bytes = 0usize;
    let hot_resident = v3.is_hot(positions[0]) && is_v3_hot_resident(v3, positions[0]);
    let slice = if positions.len() > MAX_RANKS_UNIDIR {
        &positions[positions.len() - MAX_RANKS_UNIDIR..]
    } else {
        positions
    };

    if cold.hier_or_tt {
        sc.ranges.clear();
        for &pos in slice {
            if hot_resident && v3.is_hot(pos) {
                continue;
            }
            let p = pos as usize;
            push_mapped_range(&mut sc.ranges, &v3.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
            push_mapped_range(&mut sc.ranges, &v3.rec_rel, p, p + 1, page);
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }

        for &pos in slice {
            if hot_resident && v3.is_hot(pos) {
                continue;
            }
            if let Some((start, end)) = v3.record_range_checked(pos) {
                push_mapped_range(&mut sc.ranges, &v3.records, start, end, page);
            }
        }
        let (c, b) = sc.flush();
        total_calls += c;
        total_bytes += b;
        if sc.budget_exhausted() {
            return PrefetchReport {
                cold,
                calls: total_calls,
                bytes: total_bytes,
            };
        }
    }

    if cold.swmap {
        sc.active_nodes.clear();
        for &pos in slice {
            if !v3.is_hot(pos)
                && let Some(nid) = v3.record_node_id(pos)
            {
                sc.active_nodes.push(nid);
            }
        }
        let (c, b) = prefetch_cold_swmap_nodes(g, m, &mut sc);
        total_calls += c;
        total_bytes += b;
    }

    PrefetchReport {
        cold,
        calls: total_calls,
        bytes: total_bytes,
    }
}

/// Independent warm gate before `SWTTCH03` shortcut unpacking.
pub(super) fn probe_unpack_coldness_v3(v3: &V3Data, g: &Graph, stack: &[UnpackTask]) -> Coldness {
    if !is_enabled() || stack.is_empty() {
        return Coldness::default();
    }
    if is_force_cold() {
        return Coldness { hier_or_tt: true, swmap: true };
    }

    let mut non_leaf = [None; 2];
    let mut direct_u: Option<u32> = None;
    let mid = stack.len() / 2;
    for offset in 0..stack.len() {
        let idx = if offset % 2 == 0 {
            mid.saturating_add(offset / 2)
        } else {
            mid.saturating_sub(offset / 2 + 1)
        };
        let Some(&task) = stack.get(idx) else { continue };
        if let UnpackTask::ShortcutV3(s) = task {
            if s.mid_pos == NONE {
                if direct_u.is_none() {
                    direct_u = Some(s.u_pos);
                }
            } else if non_leaf[0].is_none() {
                non_leaf[0] = Some(s.mid_pos);
            } else if non_leaf[1].is_none() {
                non_leaf[1] = Some(s.mid_pos);
                if direct_u.is_some() {
                    break;
                }
            }
        }
    }

    let page = page_size();
    let mut probes = ProbeSet::new(page);
    let mut cold = Coldness::default();
    let tt_mapped = v3.mapping().is_some();
    let tt_rel = v3.records.mincore_reliable();
    let sw_rel = g.mincore_reliable;

    for mid_pos in non_leaf.into_iter().flatten() {
        let nid = if tt_mapped && !cold.hier_or_tt {
            let Some((is_cold, n)) = probe_v3_record(&mut probes, v3, mid_pos, tt_rel) else {
                return Coldness::default();
            };
            if is_cold {
                cold.hier_or_tt = true;
            }
            n
        } else {
            v3.record_node_id(mid_pos)
        };
        if !cold.swmap
            && !v3.is_hot(mid_pos)
            && let Some(v) = nid
            && (v as usize) < g.n_nodes()
        {
            match probes.probe_elem(g.node_flags, v as usize, sw_rel) {
                Some(false) => cold.swmap = true,
                None => return Coldness::default(),
                Some(true) => {}
            }
        }
    }

    if let Some(u_pos) = direct_u {
        let nid = if tt_mapped && !cold.hier_or_tt {
            let Some((is_cold, n)) = probe_v3_record(&mut probes, v3, u_pos, tt_rel) else {
                return Coldness::default();
            };
            if is_cold {
                cold.hier_or_tt = true;
            }
            n
        } else {
            v3.record_node_id(u_pos)
        };
        if !cold.swmap
            && let Some(v) = nid
            && (v as usize) < g.n_nodes()
        {
            match probes.probe_elem(g.first_out, v as usize, sw_rel) {
                Some(false) => cold.swmap = true,
                None => return Coldness::default(),
                Some(true) => {}
            }
        }
    }

    cold
}

/// Exact `SWTTCH03` wavefront unpack prefetch mirroring [`prefetch_unpack_wave_v2`].
pub(super) fn prefetch_unpack_wave_v3(v3: &V3Data, g: &Graph, m: &Metric, cold: Coldness, tasks: &[UnpackTask], sc: &mut PrefetchScratch) {
    if !is_enabled() || !cold.any() || tasks.is_empty() || sc.budget_exhausted() {
        return;
    }
    sc.ensure_session();
    let page = page_size();

    let first_hot_target = tasks.iter().find_map(|&t| match t {
        UnpackTask::ShortcutV3(s) if s.mid_pos != NONE && v3.is_hot(s.mid_pos) => Some(s.mid_pos),
        UnpackTask::TurnLoopV3 { z_pos, .. } if v3.is_hot(z_pos) => Some(z_pos),
        _ => None,
    });
    let hot_resident = first_hot_target.is_some_and(|hp| is_v3_hot_resident(v3, hp));

    sc.ranges.clear();
    let mut any_tt = false;
    let mut any_loop = false;
    for &task in tasks {
        match task {
            UnpackTask::ShortcutV3(s) => {
                let target = if s.mid_pos != NONE { s.mid_pos } else { s.u_pos };
                if (target as usize) < v3.n && !(hot_resident && v3.is_hot(target)) {
                    let p = target as usize;
                    push_mapped_range(&mut sc.ranges, &v3.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
                    push_mapped_range(&mut sc.ranges, &v3.rec_rel, p, p + 1, page);
                    any_tt = true;
                }
            }
            UnpackTask::TurnLoopV3 { z_pos, .. } => {
                any_loop = true;
                if (z_pos as usize) < v3.n && !(hot_resident && v3.is_hot(z_pos)) {
                    let p = z_pos as usize;
                    push_mapped_range(&mut sc.ranges, &v3.block_off, p >> V2_BLOCK_SHIFT, (p >> V2_BLOCK_SHIFT) + 2, page);
                    push_mapped_range(&mut sc.ranges, &v3.rec_rel, p, p + 1, page);
                    any_tt = true;
                }
            }
            _ => {}
        }
    }
    if any_tt {
        let _ = sc.flush();
        if sc.budget_exhausted() {
            return;
        }

        for &task in tasks {
            match task {
                UnpackTask::ShortcutV3(s) => {
                    let target = if s.mid_pos != NONE { s.mid_pos } else { s.u_pos };
                    if (target as usize) < v3.n
                        && !(hot_resident && v3.is_hot(target))
                        && let Some((start, end)) = v3.record_range_checked(target)
                    {
                        let end = if s.mid_pos == NONE { (start + 4).min(end) } else { end };
                        push_mapped_range(&mut sc.ranges, &v3.records, start, end, page);
                    }
                }
                UnpackTask::TurnLoopV3 { z_pos, .. } => {
                    if (z_pos as usize) < v3.n
                        && !(hot_resident && v3.is_hot(z_pos))
                        && let Some((start, end)) = v3.record_range_checked(z_pos)
                    {
                        push_mapped_range(&mut sc.ranges, &v3.records, start, end, page);
                    }
                }
                _ => {}
            }
        }
        let _ = sc.flush();
        if sc.budget_exhausted() {
            return;
        }
    }

    if !cold.swmap && !any_loop {
        return;
    }

    sc.active_nodes.clear();
    sc.edges.clear();
    for &task in tasks {
        match task {
            UnpackTask::ShortcutV3(s) => {
                if s.mid_pos == NONE {
                    if cold.swmap
                        && let Some(nu) = v3.record_node_id(s.u_pos)
                    {
                        sc.edges.push(nu);
                    }
                } else if cold.swmap
                    && !v3.is_hot(s.mid_pos)
                    && let Some(nz) = v3.record_node_id(s.mid_pos)
                {
                    sc.active_nodes.push(nz);
                }
            }
            UnpackTask::TurnLoopV3 { z_pos, .. } => {
                if cold.swmap
                    && let Some(nz) = v3.record_node_id(z_pos)
                {
                    sc.active_nodes.push(nz);
                }
                if v3.is_hot(z_pos)
                    && let Some(rec_z) = v3.hot_climb(z_pos)
                    && let Some(tail) = rec_z.unpack_tail()
                {
                    for &w_pos in tail.loop_wits {
                        if !(hot_resident && v3.is_hot(w_pos))
                            && let Some((start, end)) = v3.record_range_checked(w_pos)
                        {
                            push_mapped_range(&mut sc.ranges, &v3.records, start, end, page);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let n_nodes = g.n_nodes();
    sc.active_nodes.retain(|&v| (v as usize) < n_nodes);
    sc.edges.retain(|&v| (v as usize) < n_nodes);
    for &v in &sc.active_nodes {
        let vi = v as usize;
        push_slice_range(&mut sc.ranges, g.first_out, vi, vi + 2, None, page);
        push_slice_range(&mut sc.ranges, g.node_flags, vi, vi + 1, None, page);
    }
    for &v in &sc.edges {
        let vi = v as usize;
        push_slice_range(&mut sc.ranges, g.first_out, vi, vi + 2, None, page);
    }
    let _ = sc.flush();
    if sc.budget_exhausted() {
        return;
    }

    if cold.swmap {
        for &v in &sc.edges {
            let vi = v as usize;
            let a_lo = g.first_out[vi] as usize;
            let a_hi = g.first_out[vi + 1] as usize;
            push_slice_range(&mut sc.ranges, g.arc_de, a_lo, a_hi, None, page);
        }
        for &v in &sc.active_nodes {
            let vi = v as usize;
            let a_lo = g.first_out[vi] as usize;
            let a_hi = g.first_out[vi + 1] as usize;
            push_slice_range(&mut sc.ranges, g.arc_de, a_lo, a_hi, None, page);
        }
        let _ = sc.flush();
        let _ = m;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_and_clamp_handles_single_byte_cross_page_and_bounds() {
        let page = 4096usize;
        let base = 0x10_0000usize;
        let m_end = base + 10_000; // 2 full pages + 1808 bytes
        let bounds = Some((base, m_end));

        // Empty range yields None.
        assert_eq!(align_and_clamp(base + 100, base + 100, m_end, bounds, page), None);
        assert_eq!(align_and_clamp(base + 200, base + 100, m_end, bounds, page), None);

        // Single byte mid-page expands to full page when within mmap bounds.
        assert_eq!(
            align_and_clamp(base + 123, base + 124, m_end, bounds, page),
            Some(PageRange { start: base, end: base + page })
        );

        // Range crossing page boundary covers both pages.
        assert_eq!(
            align_and_clamp(base + 4090, base + 4100, m_end, bounds, page),
            Some(PageRange {
                start: base,
                end: base + 2 * page
            })
        );

        // Range on the partial final page is clamped strictly to `m_end`.
        assert_eq!(
            align_and_clamp(base + 9_000, base + 9_004, m_end, bounds, page),
            Some(PageRange {
                start: base + 2 * page,
                end: m_end
            })
        );

        // Out-of-bounds range relative to mmap bounds is rejected.
        assert_eq!(align_and_clamp(base - 4, base + 4, m_end, bounds, page), None);
        assert_eq!(align_and_clamp(base + 9_990, base + 10_010, m_end, bounds, page), None);

        // Without mmap_bounds, end clamps to `slice_end` on the final page.
        let slice_end = base + 5000;
        assert_eq!(
            align_and_clamp(base + 4500, base + 4600, slice_end, None, page),
            Some(PageRange {
                start: base + page,
                end: slice_end
            })
        );
    }

    #[test]
    fn coalesce_ranges_merges_adjacent_overlapping_and_duplicates() {
        let mut empty: Vec<PageRange> = Vec::new();
        coalesce_ranges(&mut empty);
        assert!(empty.is_empty());

        let mut single = vec![PageRange { start: 4096, end: 8192 }];
        coalesce_ranges(&mut single);
        assert_eq!(single, vec![PageRange { start: 4096, end: 8192 }]);

        let mut ranges = vec![
            PageRange { start: 24576, end: 28672 },
            PageRange { start: 4096, end: 8192 },
            PageRange { start: 8192, end: 12288 },  // adjacent to [4096, 8192)
            PageRange { start: 4096, end: 8192 },   // duplicate
            PageRange { start: 10240, end: 16384 }, // overlaps [4096, 12288)
            PageRange { start: 28672, end: 30000 }, // adjacent partial tail
            PageRange { start: 4096, end: 6000 },   // contained inside [4096, 16384)
        ];
        coalesce_ranges(&mut ranges);
        assert_eq!(ranges, vec![PageRange { start: 4096, end: 16384 }, PageRange { start: 24576, end: 30000 },]);
    }

    #[test]
    fn collect_climb_ranks_fast_and_heap_paths_agree() {
        // Tree:
        //   0 -> 3 -> 5 -> 7
        //   1 -> 3
        //   2 -> 4 -> 5
        //   6 -> 7 (root)
        let parent = [3, 3, 4, 5, 5, 7, 7, NONE];

        let mut fast = Vec::new();
        let lca_fast = collect_climb_ranks(&parent, &[0, 1], &[2, 6], &mut fast);
        // Trigger heap path by passing 3 forward seeds (with a duplicate/NONE).
        let mut heap = Vec::new();
        let lca_heap = collect_climb_ranks(&parent, &[0, 1, NONE], &[2, 6], &mut heap);
        assert_eq!(fast, heap);
        assert_eq!(lca_fast, lca_heap);
        assert_eq!(
            fast,
            vec![
                (0, DIR_FWD),
                (1, DIR_FWD),
                (2, DIR_BWD),
                (3, DIR_FWD),
                (4, DIR_BWD),
                (5, DIR_BOTH),
                (6, DIR_BWD),
                (7, DIR_BOTH),
            ]
        );
        assert_eq!(lca_fast, Some(5));

        // Coincident seed: rank 3 is both forward and backward immediately.
        let mut coinc_fast = Vec::new();
        let lca_cf = collect_climb_ranks(&parent, &[3], &[3], &mut coinc_fast);
        let mut coinc_heap = Vec::new();
        let lca_ch = collect_climb_ranks(&parent, &[3, NONE, NONE], &[3], &mut coinc_heap);
        assert_eq!(coinc_fast, coinc_heap);
        assert_eq!(lca_cf, Some(0));
        assert_eq!(lca_ch, Some(0));
        assert_eq!(coinc_fast, vec![(3, DIR_BOTH), (5, DIR_BOTH), (7, DIR_BOTH)]);
    }

    #[cfg(unix)]
    #[test]
    fn mincore_detects_resident_vs_evicted_mapped_file() {
        use std::io::Write;
        let page = page_size();
        let path = std::env::temp_dir().join(format!("sidewinder-prefetch-mincore-{}-{:?}", std::process::id(), std::thread::current().id()));
        let len = page * 8;
        {
            let mut f = std::fs::File::create(&path).unwrap();
            let buf = vec![0xA5u8; len];
            f.write_all(&buf).unwrap();
            f.sync_all().unwrap();
        }
        let file = std::fs::File::open(&path).unwrap();
        // SAFETY: Test owns this temporary immutable file exclusively.
        let mmap = unsafe { memmap2::Mmap::map(&file).unwrap() };
        let base = mmap.as_ptr() as usize;
        assert_eq!(base & (page - 1), 0);

        // Touch page 0 so it is definitely resident.
        let touched = std::hint::black_box(mmap[0]);
        assert_eq!(touched, 0xA5);
        assert_eq!(is_page_resident(base, page), Some(true));

        // Advisory MADV_WILLNEED on valid clamped range must succeed.
        let mut ranges = Vec::new();
        push_slice_range(&mut ranges, &mmap[..], 0, len, Some((base, base + len)), page);
        let (calls, bytes) = flush_wave(&mut ranges);
        assert_eq!(calls, 1);
        assert_eq!(bytes, len);

        // Eviction behavior varies by OS (`MADV_DONTNEED` drops PTEs on Linux;
        // `msync(MS_INVALIDATE)` invalidates page cache on macOS). Check that
        // `is_page_resident` returns `Some(_)` cleanly without errors after
        // advising eviction and after re-touching returns `Some(true)`.
        #[cfg(target_os = "linux")]
        unsafe {
            let _ = libc::madvise(base as *mut libc::c_void, len, libc::MADV_DONTNEED);
        }
        #[cfg(target_os = "macos")]
        unsafe {
            let _ = libc::msync(base as *mut libc::c_void, len, libc::MS_INVALIDATE);
        }
        let after_evict = is_page_resident(base + page * 4, page);
        assert!(after_evict.is_some(), "mincore must succeed on mapped page");

        let re_touched = std::hint::black_box(mmap[page * 4]);
        assert_eq!(re_touched, 0xA5);
        assert_eq!(is_page_resident(base + page * 4, page), Some(true));

        drop(mmap);
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn flush_wave_dedup_skips_advised_pages_and_splits_subruns() {
        use std::io::Write;
        let page = page_size();
        let page_shift = page.trailing_zeros();
        let path = std::env::temp_dir().join(format!("sidewinder-prefetch-dedup-{}-{:?}", std::process::id(), std::thread::current().id()));
        let n_pages = 16usize;
        let len = page * n_pages;
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(&vec![0x5Au8; len]).unwrap();
            f.sync_all().unwrap();
        }
        let file = std::fs::File::open(&path).unwrap();
        // SAFETY: Test owns this temporary immutable file exclusively.
        let mmap = unsafe { memmap2::Mmap::map(&file).unwrap() };
        let base = mmap.as_ptr() as usize;
        let bounds = Some((base, base + len));

        let mut sc = PrefetchScratch::default();
        sc.ensure_session();

        // Wave 1: advise pages 0..6 -> 1 coalesced range, 6 pages.
        let mut ranges = Vec::new();
        push_slice_range(&mut ranges, &mmap[..], 0, 6 * page, bounds, page);
        let (c1, b1) = flush_wave_dedup_with_caps(
            &mut ranges,
            &mut sc.advised_pages,
            &mut sc.query_bytes,
            MAX_PREFETCH_BYTES,
            MAX_QUERY_PREFETCH_BYTES,
        );
        assert_eq!((c1, b1), (1, 6 * page));
        assert_eq!(sc.query_bytes, 6 * page);
        assert!(ranges.is_empty());

        // Wave 2: advise overlapping pages 4..10 -> pages 4..6 skipped, 6..10 advised.
        push_slice_range(&mut ranges, &mmap[..], 4 * page, 10 * page, bounds, page);
        let (c2, b2) = flush_wave_dedup_with_caps(
            &mut ranges,
            &mut sc.advised_pages,
            &mut sc.query_bytes,
            MAX_PREFETCH_BYTES,
            MAX_QUERY_PREFETCH_BYTES,
        );
        assert_eq!((c2, b2), (1, 4 * page));
        assert_eq!(sc.query_bytes, 10 * page);

        // Wave 3: re-advise pages 0..10 -> completely deduplicated (0 calls, 0 bytes).
        push_slice_range(&mut ranges, &mmap[..], 0, 10 * page, bounds, page);
        let (c3, b3) = flush_wave_dedup_with_caps(
            &mut ranges,
            &mut sc.advised_pages,
            &mut sc.query_bytes,
            MAX_PREFETCH_BYTES,
            MAX_QUERY_PREFETCH_BYTES,
        );
        assert_eq!((c3, b3), (0, 0));

        // Wave 4: clear pages 2 and 3 from the cache and advise 0..16 -> splits cleanly
        // into two maximal un-advised sub-runs: [2..4) and [10..16).
        for p in [2usize, 3usize] {
            let addr = base + p * page;
            sc.advised_pages[page_slot(addr, page_shift)] = 0;
        }
        push_slice_range(&mut ranges, &mmap[..], 0, len, bounds, page);
        let (c4, b4) = flush_wave_dedup_with_caps(
            &mut ranges,
            &mut sc.advised_pages,
            &mut sc.query_bytes,
            MAX_PREFETCH_BYTES,
            MAX_QUERY_PREFETCH_BYTES,
        );
        assert_eq!((c4, b4), (2, 8 * page));
        assert_eq!(sc.query_bytes, 18 * page);

        // Wave 5: verify byte-cap truncation does NOT mark un-issued tail pages
        // as advised and enforces per-query total byte caps across waves.
        sc.reset_session();
        sc.ensure_session();
        push_slice_range(&mut ranges, &mmap[..], 0, 8 * page, bounds, page);
        let (c5, b5) = flush_wave_dedup_with_caps(&mut ranges, &mut sc.advised_pages, &mut sc.query_bytes, 3 * page, 5 * page);
        assert_eq!((c5, b5), (1, 3 * page));
        assert_eq!(sc.query_bytes, 3 * page);
        assert!(is_page_advised(&sc.advised_pages, base + 2 * page, page_shift));
        assert!(
            !is_page_advised(&sc.advised_pages, base + 3 * page, page_shift),
            "truncated tail page must not be marked advised"
        );
        // Next wave has 2 pages of per-query budget left (5 - 3 = 2); tail pages
        // 3..5 get issued, and 5..8 remain un-advised.
        push_slice_range(&mut ranges, &mmap[..], 0, 8 * page, bounds, page);
        let (c6, b6) = flush_wave_dedup_with_caps(&mut ranges, &mut sc.advised_pages, &mut sc.query_bytes, 4 * page, 5 * page);
        assert_eq!((c6, b6), (1, 2 * page));
        assert_eq!(sc.query_bytes, 5 * page);
        assert!(is_page_advised(&sc.advised_pages, base + 4 * page, page_shift));
        assert!(!is_page_advised(&sc.advised_pages, base + 5 * page, page_shift));
        // Further waves in this session hit the per-query byte cap immediately.
        push_slice_range(&mut ranges, &mmap[..], 5 * page, 8 * page, bounds, page);
        let (c7, b7) = flush_wave_dedup_with_caps(&mut ranges, &mut sc.advised_pages, &mut sc.query_bytes, 4 * page, 5 * page);
        assert_eq!((c7, b7), (0, 0));

        drop(mmap);
        drop(file);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn force_cold_guard_restores_previous_state() {
        assert!(!is_force_cold());
        {
            let _g1 = force_cold_guard();
            assert!(is_force_cold());
            {
                let _g2 = force_cold_guard();
                assert!(is_force_cold());
            }
            assert!(is_force_cold());
        }
        assert!(!is_force_cold());
    }

    #[test]
    fn set_enabled_true_clears_latched_syscall_denial() {
        SYSCALL_DENIED.store(true, Ordering::Relaxed);
        set_enabled(true);
        assert!(!SYSCALL_DENIED.load(Ordering::Relaxed));
        assert!(is_enabled());
    }

    #[test]
    fn budget_exhausted_exits_early_and_resets_on_new_session() {
        let mut sc = PrefetchScratch::default();
        assert!(!sc.budget_exhausted());
        sc.exhaust_budget_for_test();
        assert!(sc.budget_exhausted());

        // `reset_session` clears the exhausted budget without reallocating.
        sc.reset_session();
        assert!(!sc.budget_exhausted());
    }

    #[cfg(unix)]
    #[test]
    fn probe_elem_unreliable_fallback_and_empty_seed_csr_probe() {
        use std::io::Write;
        let page = page_size();
        let path = std::env::temp_dir().join(format!("sidewinder-prefetch-probe-{}-{:?}", std::process::id(), std::thread::current().id()));
        let len = page * 4;
        {
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all(&vec![0u8; len]).unwrap();
            f.sync_all().unwrap();
        }
        let file = std::fs::File::open(&path).unwrap();
        // SAFETY: Test owns this temporary immutable file exclusively.
        let mmap = unsafe { memmap2::Mmap::map(&file).unwrap() };
        let first_slice: &[u32] = bytemuck::cast_slice(&mmap[..]);

        // Touch page 0 so it is definitely resident.
        let _ = std::hint::black_box(first_slice[0]);

        // 1. `mincore_ok == false` executes the volatile-read fallback cleanly.
        let mut probes_fb = ProbeSet::new(page);
        assert_eq!(probes_fb.probe_elem(first_slice, 0, false), Some(true));
        // Second probe on same page hits `seen` cache directly.
        assert_eq!(probes_fb.probe_elem(first_slice, 1, false), Some(true));

        // 2. Empty-seed `probe_csr_rank` checks `first[r]` before reading it:
        //    `first = [0, 0, ...]` (empty seed at r=0) -> resident, `has_entries = false`.
        let mut probes_empty = ProbeSet::new(page);
        let empty_payload: &[f32] = &[];
        assert_eq!(probe_csr_rank(&mut probes_empty, first_slice, empty_payload, 0, true), Some((false, false)));
        // Same check through the unreliable-mincore (`mincore_ok = false`) path.
        let mut probes_empty_fb = ProbeSet::new(page);
        assert_eq!(probe_csr_rank(&mut probes_empty_fb, first_slice, empty_payload, 0, false), Some((false, false)));

        // 3. Non-empty resident seed returns `Some((false, true))`.
        let non_empty_first = [0u32, 2u32];
        let payload = [1.0f32, 2.0f32];
        let mut probes_non_empty = ProbeSet::new(page);
        assert_eq!(probe_csr_rank(&mut probes_non_empty, &non_empty_first, &payload, 0, false), Some((false, true)));

        drop(mmap);
        drop(file);
        let _ = std::fs::remove_file(&path);
    }
}
