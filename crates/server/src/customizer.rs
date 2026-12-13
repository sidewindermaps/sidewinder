//! On-demand customization: a custom profile gets its own hierarchy weights,
//! made by the server in the background, so its long legs are searched under
//! an exact estimate a minute or two later. They're asked for by `prepare`,
//! for any custom profile; by a long leg whose profile no pool profile bounds
//! well (λ over `profiles::POTENTIAL_LAMBDA_MAX`), before it searches; and by
//! a long leg whose search was costly whatever its λ (it settled
//! `after_settled` or more in its first search), after it answers.
//! - **Wide before mild:** a *wide* profile (no pool profile bounds it
//!   within λ 3: its legs get the 16 M limit and can run out) comes first.
//!   A *mild* one (bounded within λ 3 meanwhile) may take at most half the
//!   hour's customizations (`mild_per_hour`), and its file only ever evicts
//!   another mild one's: files found at start-up count as wide.
//!
//! - **The runner:** one customization at a time on the whole server, on a
//!   small rayon pool of its own whose threads run at the lowest priority
//!   (`SCHED_IDLE` and nice 19 on Linux, background on macOS). A bounded
//!   queue (`QUEUE`), one entry per region and weights key: a key already
//!   queued or running isn't queued again. At most `per_hour` new ones an
//!   hour on the whole server. Only internal keys ask for them.
//! - **Cancellation:** a shutdown (a map swap is a restart) stops what's
//!   running at its next level of the elimination tree; a panic marks its
//!   key failed.
//! - **The cache:** per region, map build and engine version, under the
//!   server's state directory
//!   (`<dir>/<region>/<built_at>-<hierarchy id>-<version>/<key>.w`), so a
//!   new map or a new binary drops the old files at start-up. At most
//!   `files` a region, the least recently used evicted first, but never one
//!   used in the last `IN_USE`: the new one is refused instead. Loaded through the same
//!   checks as the pool's weights (`Pool::weights`). A file is written under
//!   a temporary name and renamed when complete; a cancelled or failed one
//!   is deleted and never served.
//! - **Disk:** a file is made only when the disk keeps `keep_free` bytes
//!   free after it.
//!
//! With no region's `files` above 0 (the default), there is no runner and no
//! cache: the server answers exactly as without this module.

use super::*;
use sidewinder_core::hierarchy::Pool;
use std::sync::{Mutex, PoisonError};
mod probe;
use sidewinder_core::hierarchy::pool::Pooled;
use sidewinder_core::hierarchy::weights;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Customizations waiting at once, over every region.
pub const QUEUE: usize = 8;
/// The most files a region's cache may be set to keep.
pub const MAX_FILES: usize = 16;
/// A key refused (the disk, a full queue, the hour's cap, every file in
/// use) isn't asked again for this long.
pub const RETRY_AFTER: Duration = Duration::from_secs(600);
/// A key whose customization failed (or panicked) isn't tried again for this long.
pub const RETRY_FAILED: Duration = Duration::from_secs(3600);
/// A cached file used this recently is never evicted for a new one.
pub const IN_USE: Duration = Duration::from_secs(600);
/// New customizations an hour on the whole server, by default.
pub const PER_HOUR: usize = 6;
/// A custom profile's long leg whose first search (its own, before Direct's
/// reference and the detour cap's retries, which its own weights don't
/// speed up) settles this many directions or more asks for the profile's
/// own weights when it's done, by default (#84). On Missouri, Safer with
/// `busy` 0.2's first searches settled 0.3-1.5 M under Safer's bound, and
/// its own weights cut them by about nine tenths: past 1 M, a leg wastes a
/// quarter of a second or more each time it's asked.
pub const AFTER_SETTLED: usize = 1_000_000;
/// How many of the hour's `per_hour` customizations mild profiles may
/// take: half, rounded down, so wide ones always have the other half.
pub fn mild_per_hour(per_hour: usize) -> usize {
    per_hour / 2
}
/// 22.45 measured bytes per arc, rounded up with 20% headroom.
const BYTES_PER_ARC: u64 = 27;
const DEFER_FOR: Duration = Duration::from_secs(30);
const MAX_DEFER: Duration = Duration::from_secs(3600);
type Probe = Arc<dyn Fn(u64) -> Result<(), String> + Send + Sync>;

/// What the customizer may use: set by `sidewinder serve`'s flags.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Where every region's cache lives (the server's state directory).
    pub dir: PathBuf,
    /// Files kept per region; a region not named, or 0, has no customizer.
    pub files: HashMap<String, usize>,
    /// The free disk a customization never takes the server below, bytes.
    pub keep_free: u64,
    /// The runner's threads.
    pub threads: usize,
    /// New customizations an hour, over every region.
    pub per_hour: usize,
    /// Optional external lock file checked read-only before starting a
    /// customization: if another process holds an exclusive flock on it,
    /// customization defers until released.
    pub lock_file: Option<PathBuf>,
    /// Memory left beyond the estimated customization, bytes.
    pub memory_margin: u64,
    /// A custom profile's long leg whose first search settled this many
    /// directions asks for its own weights, whatever its λ
    /// (`AFTER_SETTLED` by default).
    pub after_settled: usize,
}

impl Settings {
    /// The runner's threads by default: a third of the search workers, at
    /// least two (long-trips.md 2.7; 4 on the server's 12).
    pub fn threads_for(workers: usize) -> usize {
        (workers / 3).max(2)
    }

    /// Whether any region has a customizer.
    pub fn any(&self) -> bool {
        self.files.values().any(|&n| n > 0)
    }
}

/// One customization asked for.
struct Job {
    cache: Arc<Cache>,
    /// A mild profile's (bounded within λ 3 meanwhile): it yields to wide ones.
    mild: bool,
    key: String,
    params: Params,
    queued: Instant,
    ready: Instant,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// The region, hash and complete normalized key being made now.
    running: Option<(String, String, Value)>,
    /// When each customization of the last hour was queued, and whether
    /// it was a mild profile's.
    accepted: VecDeque<(Instant, bool)>,
}

/// The server's one customizer.
pub struct Runner {
    queue: Mutex<Queue>,
    wake: Condvar,
    stop: AtomicBool,
    pool: rayon::ThreadPool,
    keep_free: u64,
    per_hour: usize,
    /// `Settings::after_settled`.
    after_settled: AtomicUsize,
    probe: Mutex<Probe>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Called before each level (tests hold a customization here).
    #[cfg(test)]
    pub(crate) at_level: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Panics at the next level (tests).
    #[cfg(test)]
    pub(crate) panic_next: AtomicBool,
}

/// Lowers the calling thread's priority as far as it goes: the
/// customizer's threads only take what riders' searches leave.
fn lower_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: plain syscalls on the calling thread; a refusal is harmless.
    unsafe {
        let param = libc::sched_param { sched_priority: 0 };
        if libc::sched_setscheduler(0, libc::SCHED_IDLE, &param) != 0 {
            let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
            libc::setpriority(libc::PRIO_PROCESS, tid, 19);
        }
    }
    #[cfg(target_os = "macos")]
    // SAFETY: as above; background priority also throttles the thread's I/O.
    unsafe {
        libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG);
    }
}

impl Runner {
    /// The runner and its thread, idle until a job comes.
    pub fn start(threads: usize, keep_free: u64, per_hour: usize) -> Result<Arc<Runner>> {
        Self::start_with(threads, keep_free, per_hour, None, 6_000_000_000)
    }

    pub(crate) fn start_with(threads: usize, keep_free: u64, per_hour: usize, lock_file: Option<PathBuf>, margin: u64) -> Result<Arc<Runner>> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.max(1))
            .thread_name(|i| format!("customizer-{i}"))
            .start_handler(|_| lower_priority())
            .build()?;
        let runner = Arc::new(Runner {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            pool,
            keep_free,
            per_hour,
            after_settled: AtomicUsize::new(AFTER_SETTLED),
            probe: Mutex::new(Arc::new(move |arcs| {
                probe::check(lock_file.as_deref(), arcs.saturating_mul(BYTES_PER_ARC).saturating_add(margin))
            })),
            thread: Mutex::new(None),
            #[cfg(test)]
            at_level: Mutex::new(None),
            #[cfg(test)]
            panic_next: AtomicBool::new(false),
        });
        let worker = runner.clone();
        let handle = std::thread::Builder::new().name("customizer".into()).spawn(move || worker.work())?;
        *runner.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        Ok(runner)
    }

    fn work(self: Arc<Self>) {
        loop {
            let job = {
                let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Some(i) = q.jobs.iter().position(|j| j.ready <= Instant::now()) {
                        let job = q.jobs.remove(i).unwrap();
                        q.running = Some((
                            job.cache.region.clone(),
                            job.key.clone(),
                            weights::Profile::of(job.cache.g, "", &job.params).key(),
                        ));
                        break job;
                    }
                    let wait = q
                        .jobs
                        .iter()
                        .map(|j| j.ready.saturating_duration_since(Instant::now()))
                        .min()
                        .unwrap_or(DEFER_FOR);
                    q = self.wake.wait_timeout(q, wait).unwrap_or_else(PoisonError::into_inner).0;
                }
            };
            let stop = || {
                #[cfg(test)]
                {
                    // Not held while the hook runs: a test releases it.
                    let hook = self.at_level.lock().unwrap_or_else(PoisonError::into_inner).clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                    if self.panic_next.swap(false, Ordering::Relaxed) {
                        panic!("a test's panic");
                    }
                }
                self.stop.load(Ordering::Relaxed)
            };
            // A panic fails the key; it never leaves it `preparing`.
            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.pool.install(|| {
                    if job.queued.elapsed() >= MAX_DEFER {
                        return Made::Refused("deferral expired before start".into());
                    }
                    let probe = self.probe.lock().unwrap_or_else(PoisonError::into_inner).clone();
                    match probe(job.cache.pool.topology().n_arcs() as u64) {
                        Ok(()) => job.cache.make(&job.key, &job.params, job.mild, self.keep_free, &stop),
                        Err(why) => Made::Deferred(why),
                    }
                })
            }))
            .unwrap_or_else(|_| {
                job.cache.discard(&job.key);
                Made::Failed("panicked".into())
            });
            if let Made::Deferred(why) = made {
                job.cache.deferred(&why);
                if job.queued.elapsed() < MAX_DEFER && !self.stop.load(Ordering::Relaxed) {
                    let mut job = job;
                    job.ready = (Instant::now() + DEFER_FOR).min(job.queued + MAX_DEFER);
                    let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                    q.running = None;
                    q.jobs.push_back(job);
                } else {
                    job.cache.finished(&job.key, Made::Refused(format!("deferral expired: {why}")));
                    self.queue.lock().unwrap_or_else(PoisonError::into_inner).running = None;
                }
            } else {
                job.cache.finished(&job.key, made);
                self.queue.lock().unwrap_or_else(PoisonError::into_inner).running = None;
            }
            self.wake.notify_all();
        }
    }

    /// Queues `key` for `cache`, or why not: stopped, a full queue, or the
    /// hour's customizations all made. A key queued or running already
    /// counts as queued.
    fn enqueue(&self, cache: &Arc<Cache>, key: &str, params: &Params, mild: bool) -> Result<(), &'static str> {
        if self.stop.load(Ordering::Relaxed) {
            return Err("stopping");
        }
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if Self::holds(&q, &cache.region, key) {
            return if Self::holds_profile(&q, &cache.region, key, &weights::Profile::of(cache.g, "", params).key()) {
                Ok(())
            } else {
                Err("another profile occupies this queued hash")
            };
        }
        if q.jobs.len() >= QUEUE {
            return Err("the queue is full");
        }
        let hour = Duration::from_secs(3600);
        while q.accepted.front().is_some_and(|t| t.0.elapsed() >= hour) {
            q.accepted.pop_front();
        }
        if q.accepted.len() >= self.per_hour {
            return Err("this hour's customizations are made");
        }
        if mild && q.accepted.iter().filter(|a| a.1).count() >= mild_per_hour(self.per_hour) {
            return Err("this hour's customizations for mild profiles are made; the rest are kept for wide ones");
        }
        q.accepted.push_back((Instant::now(), mild));
        q.jobs.push_back(Job {
            cache: cache.clone(),
            mild,
            key: key.to_string(),
            params: params.clone(),
            queued: Instant::now(),
            ready: Instant::now(),
        });
        self.wake.notify_all();
        Ok(())
    }

    fn holds(q: &Queue, region: &str, key: &str) -> bool {
        q.running.as_ref().is_some_and(|(r, k, _)| r == region && k == key) || q.jobs.iter().any(|j| j.cache.region == region && j.key == key)
    }

    fn holds_profile(q: &Queue, region: &str, hash: &str, key: &Value) -> bool {
        q.running.as_ref().is_some_and(|(r, h, k)| r == region && h == hash && k == key)
            || q.jobs
                .iter()
                .any(|j| j.cache.region == region && j.key == hash && weights::Profile::of(j.cache.g, "", &j.params).key() == *key)
    }

    /// Whether `key` is queued or being made for `region`.
    pub fn preparing(&self, region: &str, key: &str) -> bool {
        Self::holds(&self.queue.lock().unwrap_or_else(PoisonError::into_inner), region, key)
    }

    /// Keys queued or being made for `region`.
    pub fn preparing_count(&self, region: &str) -> usize {
        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        q.jobs.iter().filter(|j| j.cache.region == region).count() + usize::from(q.running.as_ref().is_some_and(|(r, _, _)| r == region))
    }

    /// Stops: the queue is dropped, and what's running stops at its next
    /// level, its file deleted. Waits up to `wait` for it.
    pub fn shutdown(&self, wait: Duration) {
        self.stop.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + wait;
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        q.jobs.clear();
        self.wake.notify_all();
        while q.running.is_some() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            q = self.wake.wait_timeout(q, left).unwrap_or_else(PoisonError::into_inner).0;
        }
        drop(q);
        if let Some(h) = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = h.join();
        }
    }
}

/// How a customization ended.
pub(crate) enum Made {
    /// The file is in the cache.
    Done {
        seconds: f64,
        bytes: u64,
    },
    /// Cached already, or stopped: nothing to say.
    Nothing,
    /// The disk would go below what's kept free.
    Refused(String),
    Failed(String),
    Deferred(String),
}

struct Entry {
    pooled: Arc<Pooled>,
    /// The order of use: the least is evicted first.
    used: u64,
    /// When it was last searched under (or made); None for a file found at
    /// start-up and not used since.
    last: Option<Instant>,
    bytes: u64,
    /// A mild profile's file, which a mild one may evict; a wide one's (or
    /// one found at start-up) only a wide one may.
    mild: bool,
}

#[derive(Default)]
struct Entries {
    list: Vec<Entry>,
    tick: u64,
}

#[derive(Default)]
struct Status {
    made: u64,
    deferred: u64,
    last_deferred: Option<String>,
    refused: u64,
    failed: u64,
    /// Keys refused or failed: when, and for how long they aren't asked
    /// again (`RETRY_AFTER`, `RETRY_FAILED`).
    tried: HashMap<String, (Instant, Duration)>,
}

/// One region's cache of customized profiles.
pub struct Cache {
    region: String,
    dir: PathBuf,
    files: usize,
    g: &'static Graph,
    pool: Arc<Pool>,
    runner: Arc<Runner>,
    entries: Mutex<Entries>,
    generation: AtomicU64,
    status: Mutex<Status>,
    /// The map's custom metrics (`Map::custom`): emptied when a file comes
    /// or goes, so none keeps an evicted file mapped (its disk held).
    custom: Arc<Mutex<crate::profiles::Lru>>,
    /// `IN_USE`, in milliseconds (tests shorten it).
    in_use_ms: AtomicU64,
}

/// A cached file's name: its key and `.w`.
fn file_name(key: &str) -> String {
    format!("{key}.w")
}

fn is_key(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// A build directory's name, as `Cache::open` makes them:
/// `<built_at>-<hierarchy id>-<version>` (or before 0.38.0's review,
/// without the version).
fn is_build(name: &str) -> bool {
    let mut parts = name.splitn(3, '-');
    let (Some(at), Some(id)) = (parts.next(), parts.next()) else {
        return false;
    };
    let version = parts.next().unwrap_or("0");
    !at.is_empty() && at.bytes().all(|b| b.is_ascii_digit()) && is_key(id) && !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// The bytes free to an unprivileged user on `dir`'s file system.
pub fn free_bytes(dir: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: statvfs fills the struct it's given from a NUL-terminated path.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        anyhow::bail!("statvfs {}: {}", dir.display(), std::io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
}

impl Cache {
    /// The region's cache for this map and binary: its directory made,
    /// other builds' directories and unfinished files deleted, and the
    /// files left loaded (the newest `files`, by when they were made). Only
    /// names it makes itself are touched; anything else under `root` is
    /// left alone. `custom` is the map's custom metrics. Returns what it
    /// removed, for the log.
    pub fn open(
        region: &str,
        root: &Path,
        files: usize,
        g: &'static Graph,
        pool: Arc<Pool>,
        runner: Arc<Runner>,
        custom: Arc<Mutex<crate::profiles::Lru>>,
    ) -> Result<(Arc<Cache>, Vec<String>)> {
        anyhow::ensure!(
            !region.is_empty() && region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "a region id of letters, digits and dashes, not {region:?}"
        );
        anyhow::ensure!(!pool.profiles.is_empty(), "a hierarchy without profiles");
        if pool.down.is_none() {
            anyhow::bail!("region {region}: customizer requires downward topology in .hier (rebuild without --no-down)");
        }
        let build = format!("{}-{}-{}", g.meta()["built_at_unix"].as_i64().unwrap_or(0), pool.id, env!("CARGO_PKG_VERSION"));
        let region_dir = root.join(region);
        std::fs::create_dir_all(&region_dir).with_context(|| format!("making {}", region_dir.display()))?;
        let mut removed = Vec::new();
        for e in std::fs::read_dir(&region_dir)?.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let p = e.path();
            if name != build && is_build(&name) && p.is_dir() {
                std::fs::remove_dir_all(&p).with_context(|| format!("removing {}", p.display()))?;
                removed.push(p.display().to_string());
            }
        }
        let dir = region_dir.join(&build);
        std::fs::create_dir_all(&dir)?;
        let mut found: Vec<(std::time::SystemTime, Arc<Pooled>, u64)> = Vec::new();
        for e in std::fs::read_dir(&dir)?.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            let key = name.strip_suffix(".w").filter(|k| is_key(k));
            let loaded = key.map(|k| {
                pool.weights(&p, g).and_then(|w| {
                    anyhow::ensure!(w.key_hash == k, "customized for {}, not {k}", w.key_hash);
                    Ok(w)
                })
            });
            match loaded {
                Some(Ok(w)) => {
                    let meta = e.metadata()?;
                    found.push((meta.modified()?, Arc::new(w), meta.len()));
                }
                Some(Err(why)) => {
                    std::fs::remove_file(&p)?;
                    removed.push(format!("{}: {why:#}", p.display()));
                }
                None => {
                    // Its own unfinished writes; anything else is left.
                    if name.strip_suffix(".w.partial").is_some_and(is_key) && p.is_file() {
                        std::fs::remove_file(&p)?;
                        removed.push(p.display().to_string());
                    }
                }
            }
        }
        found.sort_by_key(|f| std::cmp::Reverse(f.0));
        for (_, w, _) in found.drain(files.min(found.len())..) {
            std::fs::remove_file(&w.path)?;
            removed.push(format!("{}: over {files} files", w.path.display()));
        }
        let mut entries = Entries::default();
        for (_, pooled, bytes) in found.into_iter().rev() {
            entries.tick += 1;
            entries.list.push(Entry {
                pooled,
                used: entries.tick,
                last: None,
                bytes,
                mild: false,
            });
        }
        let cache = Arc::new(Cache {
            region: region.to_string(),
            dir,
            files,
            g,
            pool,
            runner,
            entries: Mutex::new(entries),
            generation: AtomicU64::new(0),
            status: Mutex::new(Status::default()),
            custom,
            in_use_ms: AtomicU64::new(IN_USE.as_millis() as u64),
        });
        Ok((cache, removed))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Shortens `IN_USE` (tests).
    #[cfg(test)]
    pub(crate) fn set_in_use(&self, d: Duration) {
        self.in_use_ms.store(d.as_millis() as u64, Ordering::Relaxed);
    }

    /// Changes each time a file comes or goes (diagnostics and tests).
    /// The worker clears metrics itself; requests never retire mappings.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// The cached profiles.
    pub fn profiles(&self) -> Vec<Arc<Pooled>> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .map(|e| e.pooled.clone())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner).list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether this hash is occupied. Exact hits must use `has_profile`.
    pub fn has(&self, key: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .any(|e| e.pooled.key_hash == key)
    }

    pub fn has_profile(&self, hash: &str, p: &Params) -> bool {
        let key = weights::Profile::of(self.g, "", p).key();
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .any(|e| e.pooled.key_hash == hash && e.pooled.key == key)
    }

    /// A cached profile was searched under, as its own estimate or another's
    /// bound: it's evicted last, and not within `IN_USE`.
    pub fn touch(&self, potentials: &Arc<sidewinder_core::hierarchy::customize::Potentials>) {
        let mut e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        e.tick += 1;
        let tick = e.tick;
        if let Some(x) = e.list.iter_mut().find(|x| Arc::ptr_eq(&x.pooled.potentials, potentials)) {
            x.used = tick;
            x.last = Some(Instant::now());
        }
    }

    /// The file a new one would evict: the least recently used, if the
    /// cache is full (its key and bytes); Err if that one was used within
    /// `IN_USE`. A mild profile's new file evicts only a mild one's.
    fn room(&self, mild: bool) -> Result<Option<(String, u64)>, String> {
        let e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if e.list.len() < self.files {
            return Ok(None);
        }
        let Some(x) = e.list.iter().filter(|x| !mild || x.mild).min_by_key(|x| x.used) else {
            return if mild {
                Err(format!("all {} files are wide profiles', kept from a mild one", self.files))
            } else {
                Ok(None)
            };
        };
        let in_use = Duration::from_millis(self.in_use_ms.load(Ordering::Relaxed));
        if x.last.is_some_and(|t| t.elapsed() < in_use) {
            return Err(format!("all {} files used in the last {} s", self.files, in_use.as_secs()));
        }
        Ok(Some((x.pooled.key_hash.clone(), x.bytes)))
    }

    /// Forgets a refused or failed key for `wait`.
    fn refuse(&self, key: &str, wait: Duration, failed: bool) {
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        if failed {
            s.failed += 1;
        } else {
            s.refused += 1;
        }
        s.tried.insert(key.to_string(), (Instant::now(), wait));
    }

    /// Deletes what a customization that panicked may have left of `key`.
    fn discard(&self, key: &str) {
        if !self.has(key) {
            let path = self.dir.join(file_name(key));
            let _ = std::fs::remove_file(self.dir.join(format!("{}.partial", file_name(key))));
            let _ = std::fs::remove_file(path);
        }
    }

    /// Whether `key` is queued or being made.
    pub fn preparing(&self, key: &str) -> bool {
        self.runner.preparing(&self.region, key)
    }

    /// How many directions a custom profile's long leg settles in its first
    /// search before it asks for the profile's own weights
    /// (`Settings::after_settled`).
    pub fn after_settled(&self) -> usize {
        self.runner.after_settled.load(Ordering::Relaxed)
    }

    /// Whether `p`'s own weights (under `hash`) are queued or being made.
    pub fn preparing_profile(&self, hash: &str, p: &Params) -> bool {
        Runner::holds_profile(
            &self.runner.queue.lock().unwrap_or_else(PoisonError::into_inner),
            &self.region,
            hash,
            &weights::Profile::of(self.g, "", p).key(),
        )
    }

    /// Asks for `p`'s weights: true when they're cached, queued or being
    /// made; false when refused (a full queue, the hour's cap, every file
    /// in use, or the key refused or failed lately). Only for internal keys.
    pub fn request(self: &Arc<Self>, key: &str, p: &Params) -> bool {
        self.request_as(key, p, false)
    }

    /// `request`, for a mild profile (`mild`: bounded within λ 3 meanwhile)
    /// or a wide one: a mild one yields to wide ones, in the hour's
    /// customizations and in the files kept.
    pub fn request_as(self: &Arc<Self>, key: &str, p: &Params, mild: bool) -> bool {
        if self.has_profile(key, p) {
            return true;
        }
        if self.has(key) {
            return false; // A different complete key occupies this hash.
        }
        {
            let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
            s.tried.retain(|_, (at, wait)| at.elapsed() < *wait);
            if s.tried.contains_key(key) {
                return false;
            }
        }
        if self.runner.preparing(&self.region, key) {
            return self.preparing_profile(key, p);
        }
        if let Err(why) = self.room(mild) {
            eprintln!("customizer {}: refused {key}: {why}", self.region);
            self.refuse(key, RETRY_AFTER, false);
            return false;
        }
        match self.runner.enqueue(self, key, p, mild) {
            Ok(()) => true,
            Err(why) => {
                eprintln!("customizer {}: refused {key}: {why}", self.region);
                self.refuse(key, RETRY_AFTER, false);
                false
            }
        }
    }

    /// Makes `key`'s file (on the runner's pool): Done, or why not.
    fn make(&self, key: &str, params: &Params, mild: bool, keep_free: u64, stop: &(dyn Fn() -> bool + Sync)) -> Made {
        if self.has_profile(key, params) {
            return Made::Nothing;
        }
        if self.has(key) {
            return Made::Refused("a different profile occupies this hash".into());
        }
        let started = Instant::now();
        let profile = weights::Profile::of(self.g, "custom", params);
        if profile.key_hash() != key {
            return Made::Failed(format!("key {} for {key}", profile.key_hash()));
        }
        let topology = self.pool.topology().clone();
        let need = 4 * topology.n_arcs() as u64 + (1 << 20);
        // Room first: the least recently used file goes if the cache is
        // full, and its bytes count as free; none used lately goes.
        let evict = match self.room(mild) {
            Ok(e) => e,
            Err(why) => return Made::Refused(why),
        };
        let free = match free_bytes(&self.dir) {
            Ok(f) => f,
            Err(e) => return Made::Failed(format!("{e:#}")),
        };
        let potential_free = evict.as_ref().map_or(0, |e| e.1);
        if free.saturating_add(potential_free) < need.saturating_add(keep_free) {
            return Made::Refused("not enough disk after customization and reserve".into());
        }
        if let Some((old, _)) = evict
            && let Err(why) = self.evict(&old)
        {
            return Made::Refused(why);
        }
        // Only the filesystem knows whether the unlinked mapping freed disk.
        match free_bytes(&self.dir) {
            Ok(free) if free >= need.saturating_add(keep_free) => {}
            Ok(_) => return Made::Refused("not enough disk actually freed after eviction".into()),
            Err(e) => return Made::Failed(format!("{e:#}")),
        }
        let Some(down) = self.pool.down.as_deref() else {
            return Made::Failed(format!(
                "region {}: customizer requires downward topology in .hier (rebuild without --no-down)",
                self.region
            ));
        };
        let Some(c) = weights::customize_until(self.g, &topology, down, &profile, stop) else {
            return Made::Nothing;
        };
        if stop() {
            return Made::Nothing;
        }
        let path = self.dir.join(file_name(key));
        let meta = json!({
            "seconds": {"weights": c.seconds[0], "triangles": c.seconds[1], "rounding": c.seconds[2]},
            "threads": rayon::current_num_threads(),
            "version": env!("CARGO_PKG_VERSION"),
            "by": "server",
        });
        let written = weights::write(&path, self.g, &self.pool.id, &profile, &c, &meta);
        drop(c);
        let bytes = match written {
            Ok(b) => b,
            Err(e) => {
                let mut partial = path.clone().into_os_string();
                partial.push(".partial");
                let _ = std::fs::remove_file(partial);
                let _ = std::fs::remove_file(&path);
                return Made::Failed(format!("writing {}: {e:#}", path.display()));
            }
        };
        if stop() {
            let _ = std::fs::remove_file(&path);
            return Made::Nothing;
        }
        let pooled = match self.pool.weights(&path, self.g) {
            Ok(w) if w.key_hash == key && w.key == profile.key() => w,
            Ok(w) => {
                let _ = std::fs::remove_file(&path);
                return Made::Failed(format!("read back as {}", w.key_hash));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Made::Failed(format!("reading {} back: {e:#}", path.display()));
            }
        };
        let mut e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        e.tick += 1;
        let used = e.tick;
        e.list.push(Entry {
            pooled: Arc::new(pooled),
            used,
            last: Some(Instant::now()),
            bytes,
            mild,
        });
        drop(e);
        self.changed();
        Made::Done {
            seconds: started.elapsed().as_secs_f64(),
            bytes,
        }
    }

    /// A file came or went: custom metrics are made again, under what the
    /// cache now holds.
    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.clear_metrics();
    }

    fn clear_metrics(&self) {
        let retired = self.custom.lock().unwrap_or_else(PoisonError::into_inner).take();
        // Runs only on the worker; no shared mutex is held during munmap.
        drop(retired);
    }

    /// Revalidate and detach atomically. A search can acquire references
    /// only through entries while this mutex is held.
    fn evict(&self, key: &str) -> Result<(), String> {
        self.clear_metrics();
        let gone = {
            let mut e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(i) = e.list.iter().position(|x| x.pooled.key_hash == key) else {
                return Err("eviction candidate disappeared".into());
            };
            let x = &e.list[i];
            let in_use = Duration::from_millis(self.in_use_ms.load(Ordering::Relaxed));
            if x.last.is_some_and(|t| t.elapsed() < in_use)
                || Arc::strong_count(&x.pooled) > 1
                || Arc::strong_count(&x.pooled.potentials) > 1
                || x.pooled.potentials.is_mapping_shared()
            {
                return Err("eviction candidate recently used or still held by a search".into());
            }
            e.list.remove(i)
        };
        if let Err(e) = std::fs::remove_file(&gone.pooled.path) {
            // No new cache entry can be inserted by another worker. Keep
            // the file tracked if unlink failed; it reclaimed no disk.
            self.entries.lock().unwrap_or_else(PoisonError::into_inner).list.push(gone);
            return Err(format!("unlink: {e}"));
        }
        drop(gone);
        self.changed();
        eprintln!("customizer {}: evicted {key}", self.region);
        Ok(())
    }

    fn deferred(&self, why: &str) {
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        s.deferred += 1;
        s.last_deferred = Some(why.to_string());
        eprintln!("customizer {}: deferred: {why}", self.region);
    }

    /// Records and logs how a customization ended.
    fn finished(&self, key: &str, made: Made) {
        match made {
            Made::Done { seconds, bytes } => {
                self.status.lock().unwrap_or_else(PoisonError::into_inner).made += 1;
                eprintln!(
                    "customizer {}: made {key} in {seconds:.1} s ({:.1} MB); {} of {} files",
                    self.region,
                    bytes as f64 / 1e6,
                    self.len(),
                    self.files
                );
            }
            Made::Nothing => {}
            Made::Deferred(why) => self.deferred(&why),
            Made::Refused(why) => {
                self.refuse(key, RETRY_AFTER, false);
                eprintln!("customizer {}: refused {key}: {why}", self.region);
            }
            Made::Failed(why) => {
                self.refuse(key, RETRY_FAILED, true);
                eprintln!("customizer {}: failed {key}: {why}", self.region);
            }
        }
    }

    /// What health says of the region's cache.
    pub fn health(&self) -> Value {
        let s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        json!({
            "files": self.files,
            "cached": self.len(),
            "preparing": self.runner.preparing_count(&self.region),
            "made": s.made,
            "deferred": s.deferred,
            "lastDeferred": s.last_deferred,
            "refused": s.refused,
            "failed": s.failed,
        })
    }
}

use anyhow::Context;

impl App {
    /// Custom profiles' own weights, made on demand in the regions `settings`
    /// turns on. A region without a hierarchy, or whose cache can't be opened,
    /// serves without it, and the log says why. With no region on, nothing changes.
    pub fn with_customizer(mut self, settings: &customizer::Settings) -> Result<App> {
        if !settings.any() {
            return Ok(self);
        }
        let runner = customizer::Runner::start_with(
            settings.threads,
            settings.keep_free,
            settings.per_hour,
            settings.lock_file.clone(),
            settings.memory_margin,
        )?;
        runner.after_settled.store(settings.after_settled, Ordering::Relaxed);
        let mut on = false;
        for map in &mut self.maps {
            let files = settings.files.get(&map.region).copied().unwrap_or(0).min(customizer::MAX_FILES);
            if files == 0 {
                continue;
            }
            let Some(pool) = map.hierarchy.clone() else {
                eprintln!("customizer {}: off: no hierarchy", map.region);
                continue;
            };
            match customizer::Cache::open(&map.region, &settings.dir, files, map.g, pool, runner.clone(), map.custom.clone()) {
                Ok((cache, removed)) => {
                    for r in removed {
                        eprintln!("customizer {}: removed {r}", map.region);
                    }
                    eprintln!(
                        "customizer {}: on, {} of {files} files cached in {}; {} threads, {:.1} GB kept free",
                        map.region,
                        cache.len(),
                        cache.dir().display(),
                        settings.threads,
                        settings.keep_free as f64 / 1e9
                    );
                    map.cache = Some(cache);
                    let retired = map.custom.lock().unwrap_or_else(PoisonError::into_inner).take();
                    drop(retired);
                    on = true;
                }
                Err(e) => eprintln!("customizer {}: failed to start: {e:#}; off", map.region),
            }
        }
        if on {
            self.customizer = Some(runner);
        } else {
            runner.shutdown(Duration::from_secs(1));
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::town::{town, write_pool};
    use sidewinder_core::hierarchy::weights::Profile;

    fn fixture(name: &str) -> (Arc<Cache>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("sidewinder-m6-review-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = town();
        let pool = write_pool(g, &dir.join("map"), &["safer", "direct"]);
        let runner = Runner::start_with(1, 0, usize::MAX, None, 0).unwrap();
        *runner.probe.lock().unwrap() = Arc::new(|_| Ok(()));
        let (cache, _) = Cache::open("review", &dir.join("cache"), 1, g, pool, runner, Default::default()).unwrap();
        cache.set_in_use(Duration::ZERO);
        (cache, dir)
    }

    fn wide() -> Params {
        sidewinder_core::preferences::resolve("bike", Some("safer"), Some(&json!({"parks": 5, "vibrant": 5})), Default::default())
            .unwrap()
            .params
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn retry_now(cache: &Cache, expire: bool) {
        let mut q = cache.runner.queue.lock().unwrap();
        let job = q.jobs.front_mut().unwrap();
        job.ready = Instant::now();
        if expire {
            job.queued = Instant::now() - MAX_DEFER;
        }
        cache.runner.wake.notify_all();
    }

    #[test]
    fn admission_defers_retries_and_expires_without_failing() {
        let (cache, dir) = fixture("defer");
        let p = wide();
        let hash = Profile::of(cache.g, "", &p).key_hash();
        *cache.runner.probe.lock().unwrap() = Arc::new(|arcs| {
            assert!(arcs > 0);
            Err("host memory test".into())
        });
        assert!(cache.request(&hash, &p));
        wait_for(|| cache.health()["deferred"] == 1 && !cache.runner.queue.lock().unwrap().jobs.is_empty());
        assert!(cache.preparing_profile(&hash, &p));
        assert!(cache.request(&hash, &p), "still deduplicated");
        assert_eq!(cache.runner.queue.lock().unwrap().accepted.len(), 1);
        assert_eq!(cache.health()["lastDeferred"], "host memory test");
        assert_eq!(cache.health()["failed"], 0);
        assert_eq!(cache.health()["refused"], 0);
        *cache.runner.probe.lock().unwrap() = Arc::new(|_| Ok(()));
        retry_now(&cache, false);
        wait_for(|| !cache.preparing(&hash));
        assert!(cache.has_profile(&hash, &p));
        let mut p = p;
        p.vibrant_factor *= 1.1;
        let hash = Profile::of(cache.g, "", &p).key_hash();
        *cache.runner.probe.lock().unwrap() = Arc::new(|_| Err("rebuild lock test".into()));
        assert!(cache.request(&hash, &p));
        wait_for(|| cache.health()["deferred"] == 2 && !cache.runner.queue.lock().unwrap().jobs.is_empty());
        retry_now(&cache, true);
        wait_for(|| !cache.preparing(&hash));
        assert_eq!(cache.health()["failed"], 0);
        assert_eq!(cache.health()["refused"], 1);
        cache.runner.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn admission_is_checked_when_worker_starts_not_when_queued() {
        let (cache, dir) = fixture("start-time");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let go_rx = Mutex::new(go_rx);
        *cache.runner.at_level.lock().unwrap() = Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            go_rx.lock().unwrap().recv().unwrap();
        }));
        let p = wide();
        let hash = Profile::of(cache.g, "", &p).key_hash();
        assert!(cache.request(&hash, &p));
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut other = p.clone();
        other.vibrant_factor *= 1.1;
        let other_hash = Profile::of(cache.g, "", &other).key_hash();
        assert!(cache.request(&other_hash, &other));
        *cache.runner.probe.lock().unwrap() = Arc::new(|_| Err("new memory pressure".into()));
        *cache.runner.at_level.lock().unwrap() = None;
        go_tx.send(()).unwrap();
        wait_for(|| cache.health()["deferred"] == 1);
        assert!(cache.has_profile(&hash, &p));
        assert!(!cache.has_profile(&other_hash, &other));
        assert!(cache.preparing_profile(&other_hash, &other));
        cache.runner.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forced_hash_collision_uses_bound_and_never_hits_custom_cache() {
        let (cache, dir) = fixture("collision");
        let p = wide();
        let hash = Profile::of(cache.g, "", &p).key_hash();
        // Metadata is loaded from the existing weights format. Only its
        // hash is replaced, forcing two distinct complete keys to collide.
        let path = &cache.pool.profiles[0].path;
        let mut pooled = cache.pool.weights(path, cache.g).unwrap();
        pooled.key_hash = hash.clone();
        assert_ne!(pooled.key, Profile::of(cache.g, "", &p).key());
        let expected = sidewinder_core::cost::bound(&pooled.params, &p, pooled.least_turn);
        let estimate = Pool::potential_among(cache.g, &p, &[&pooled]);
        assert_eq!(estimate.map(|e| (e.divide, e.per_m)), expected);
        assert_ne!(expected, Some((1.0, 0.0)));
        cache.entries.lock().unwrap().list.push(Entry {
            pooled: Arc::new(pooled),
            used: 1,
            last: None,
            bytes: 0,
            mild: false,
        });
        assert!(!cache.has_profile(&hash, &p));
        assert!(!cache.request(&hash, &p), "must not claim this profile is cached or overwrite its collision");
        cache.runner.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn eviction_rechecks_touch_and_live_handles_after_room_check() {
        let (cache, dir) = fixture("eviction-race");
        let p = wide();
        let hash = Profile::of(cache.g, "", &p).key_hash();
        assert!(cache.request(&hash, &p));
        wait_for(|| !cache.preparing(&hash));
        let (candidate, _) = cache.room(false).unwrap().unwrap();
        let handles = cache.profiles();
        let potentials = handles[0].potentials.clone();
        let mapping = Arc::downgrade(potentials.mapping().unwrap());
        drop(handles);
        cache.set_in_use(IN_USE);
        cache.touch(&potentials);
        drop(potentials);
        assert!(cache.evict(&candidate).is_err(), "a touch after room() protects it");
        cache.set_in_use(Duration::ZERO);
        let handles = cache.profiles();
        assert!(cache.evict(&candidate).is_err(), "a pooled handle protects it");
        let potentials = handles[0].potentials.clone();
        drop(handles);
        assert!(cache.evict(&candidate).is_err(), "a search's potential protects it");
        let held_mapping = potentials.mapping().unwrap().clone();
        drop(potentials);
        assert!(cache.evict(&candidate).is_err(), "mapped disk cannot count as reclaimed");
        assert!(cache.dir.join(file_name(&hash)).exists());
        drop(held_mapping);
        assert!(cache.evict(&candidate).is_ok());
        assert!(mapping.upgrade().is_none());
        assert!(!cache.dir.join(file_name(&hash)).exists());
        cache.runner.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retired_metrics_are_detached_before_drop() {
        let (cache, dir) = fixture("retirement");
        let p = wide();
        let hash = Profile::of(cache.g, "", &p).key_hash();
        assert!(cache.request(&hash, &p));
        wait_for(|| !cache.preparing(&hash));
        let pooled = cache.profiles().pop().unwrap();
        let mapping = Arc::downgrade(pooled.potentials.mapping().unwrap());
        let metric =
            Arc::new(Metric::lazy(cache.g, p.clone()).with_potential(Some(sidewinder_core::hierarchy::customize::Estimate::exact(pooled.potentials.clone()))));
        cache.custom.lock().unwrap().get_or_make(&p, || metric);
        drop(pooled);
        // Simulate the worker's retirement. No request can become the
        // last mapping owner through stale-generation LRU cleanup anymore.
        let retired = cache.custom.lock().unwrap().take();
        assert!(cache.custom.try_lock().is_ok());
        let entries = std::mem::take(&mut cache.entries.lock().unwrap().list);
        drop(entries);
        assert!(mapping.upgrade().is_some(), "retirement still owns the mapping");
        drop(retired);
        assert!(mapping.upgrade().is_none(), "last mapping drops after mutex release");
        cache.runner.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
