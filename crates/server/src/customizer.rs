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
//!   hour on the whole server. By default (`public_hits == 0`), only internal
//!   keys ask for them; when `public_hits > 0`, eligible public keys may
//!   promote repeated profiles via qualifying `/v1/route` hits within isolated
//!   public hourly, mild, queue, priority, and cache-eviction limits.
//!   `POST /v1/profiles/prepare` remains internal-only for queueing.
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
/// Most waiting queue slots public customizations may occupy at once, leaving
/// at least half of `QUEUE` reserved for internal jobs.
pub const PUBLIC_QUEUE: usize = QUEUE / 2;
/// Maximum distinct `(region, key_hash)` entries kept in the rolling public
/// hit tracker and public refusal cooldown tables.
pub const MAX_PUBLIC_TRACKED: usize = 256;
/// Rolling window over which qualifying public hits accumulate toward
/// `Settings::public_hits`.
pub const PUBLIC_HIT_WINDOW: Duration = Duration::from_secs(3600);
/// Cap on exact timestamps retained per tracked public hit entry.
const MAX_PUBLIC_TIMESTAMPS: usize = 256;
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
/// Effective hourly customization budget for public callers.
///
/// Disabled (`0`) when `public_hits == 0` or `per_hour <= 1`, so internal
/// callers always retain at least one guaranteed slot per hour whenever
/// `per_hour >= 1`.
/// - `configured == None`: automatic `(per_hour / 3).max(1)` for `per_hour >= 2`.
/// - `configured == Some(0)`: explicitly disabled (`0`).
/// - `configured == Some(n)`: clamped to `<= per_hour - 1`.
pub fn public_per_hour(per_hour: usize, public_hits: usize, configured: Option<usize>) -> usize {
    if public_hits == 0 || per_hour <= 1 {
        return 0;
    }
    let raw = match configured {
        None => (per_hour / 3).max(1),
        Some(n) => n,
    };
    raw.min(per_hour - 1)
}

/// Maximum mild customizations per hour that public callers may take.
///
/// Returns `0` when `public_limit == 0` or `mild_per_hour(per_hour) <= 1`, and
/// otherwise `(public_limit / 2).max(1).min(mild_per_hour(per_hour) - 1)` so
/// internal mild profiles always retain dedicated hourly capacity whenever
/// `mild_per_hour(per_hour) >= 1`.
pub fn public_mild_per_hour(per_hour: usize, public_limit: usize) -> usize {
    let mild_limit = mild_per_hour(per_hour);
    if public_limit == 0 || mild_limit <= 1 {
        return 0;
    }
    (public_limit / 2).max(1).min(mild_limit - 1)
}

/// Who initiated an on-demand customization: governs queue priority, hourly
/// budget isolation, and cache eviction protection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Origin {
    #[default]
    Internal,
    Public,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Internal => "internal",
            Origin::Public => "public",
        }
    }
}

/// Whether a route request may ask the customizer for a profile's own weights,
/// and under which isolation class.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CustomizeAccess {
    #[default]
    Off,
    Internal,
    Public,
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
    /// Qualifying route hits within `PUBLIC_HIT_WINDOW` required before a
    /// public caller's custom profile enqueues customization; `0` (default)
    /// disables public promotion.
    pub public_hits: usize,
    /// Maximum new public customizations per hour across the server; `None`
    /// selects `public_per_hour(per_hour, public_hits, None)` automatically,
    /// `Some(0)` disables public customization explicitly.
    pub public_per_hour: Option<usize>,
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
    /// Internal jobs outrank public jobs of the same class and may not be
    /// evicted by public jobs.
    origin: Origin,
    key: String,
    params: Params,
    queued: Instant,
    ready: Instant,
}

impl Job {
    /// Lower number runs first: Internal wide > Public wide > Internal mild > Public mild.
    fn priority(&self) -> u8 {
        match (self.origin, self.mild) {
            (Origin::Internal, false) => 0,
            (Origin::Public, false) => 1,
            (Origin::Internal, true) => 2,
            (Origin::Public, true) => 3,
        }
    }
}

struct Accepted {
    at: Instant,
    mild: bool,
    origin: Origin,
}

struct Running {
    region: String,
    key: String,
    profile_key: Value,
    promoted_internal: bool,
    promoted_wide: bool,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// The region, hash and complete normalized key being made now.
    running: Option<Running>,
    /// When each customization of the last hour was queued, whether it was
    /// mild, and whether it came from a public caller.
    accepted: VecDeque<Accepted>,
}

struct PublicHitEntry {
    hits: VecDeque<Instant>,
    overflow: usize,
    last: Instant,
    used: u64,
}

/// Strictly bounded rolling hit table for public custom profile promotion.
#[derive(Default)]
struct PublicHits {
    entries: HashMap<(String, String), PublicHitEntry>,
    tick: u64,
}

impl PublicHits {
    fn record_at(&mut self, region: &str, key: &str, now: Instant, threshold: usize) -> bool {
        if threshold == 0 {
            return false;
        }
        if threshold == 1 {
            self.entries.remove(&(region.to_string(), key.to_string()));
            return true;
        }
        self.tick += 1;
        let tick = self.tick;
        let k = (region.to_string(), key.to_string());
        if let Some(entry) = self.entries.get_mut(&k) {
            if now.saturating_duration_since(entry.last) >= PUBLIC_HIT_WINDOW {
                entry.hits.clear();
                entry.overflow = 0;
            } else {
                while entry.hits.front().is_some_and(|t| now.saturating_duration_since(*t) >= PUBLIC_HIT_WINDOW) {
                    entry.hits.pop_front();
                }
            }
            entry.last = now;
            entry.used = tick;
            if entry.hits.len() < MAX_PUBLIC_TIMESTAMPS {
                entry.hits.push_back(now);
            } else {
                entry.overflow = entry.overflow.saturating_add(1);
            }
            if entry.hits.len().saturating_add(entry.overflow) >= threshold {
                self.entries.remove(&k);
                return true;
            }
            return false;
        }
        if self.entries.len() >= MAX_PUBLIC_TRACKED {
            self.entries.retain(|_, e| now.saturating_duration_since(e.last) < PUBLIC_HIT_WINDOW);
            if self.entries.len() >= MAX_PUBLIC_TRACKED
                && let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        let mut hits = VecDeque::with_capacity(threshold.min(8));
        hits.push_back(now);
        self.entries.insert(
            k,
            PublicHitEntry {
                hits,
                overflow: 0,
                last: now,
                used: tick,
            },
        );
        false
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The server's one customizer.
pub struct Runner {
    queue: Mutex<Queue>,
    wake: Condvar,
    stop: AtomicBool,
    pool: rayon::ThreadPool,
    keep_free: u64,
    per_hour: usize,
    public_hits: usize,
    public_per_hour: usize,
    public_mild_per_hour: usize,
    public_tracker: Mutex<PublicHits>,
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
        Self::start_with(threads, keep_free, per_hour, None, 6_000_000_000, 0, None)
    }

    pub(crate) fn start_with(
        threads: usize,
        keep_free: u64,
        per_hour: usize,
        lock_file: Option<PathBuf>,
        margin: u64,
        public_hits: usize,
        configured_public_per_hour: Option<usize>,
    ) -> Result<Arc<Runner>> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.max(1))
            .thread_name(|i| format!("customizer-{i}"))
            .start_handler(|_| lower_priority())
            .build()?;
        let public_budget = public_per_hour(per_hour, public_hits, configured_public_per_hour);
        let public_mild_budget = public_mild_per_hour(per_hour, public_budget);
        let runner = Arc::new(Runner {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            pool,
            keep_free,
            per_hour,
            public_hits,
            public_per_hour: public_budget,
            public_mild_per_hour: public_mild_budget,
            public_tracker: Mutex::new(PublicHits::default()),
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

    /// Whether public callers may promote custom profiles on this runner.
    pub fn public_enabled(&self) -> bool {
        self.public_hits > 0 && self.public_per_hour > 0
    }

    /// Configured hit threshold for public auto-promotion (`0` when disabled).
    pub fn public_hits(&self) -> usize {
        self.public_hits
    }

    /// Effective hourly budget cap for public customizations.
    pub fn public_per_hour(&self) -> usize {
        self.public_per_hour
    }

    /// Effective hourly budget cap for public mild customizations.
    pub fn public_mild_per_hour(&self) -> usize {
        self.public_mild_per_hour
    }

    /// Number of distinct `(region, key_hash)` entries currently in the
    /// bounded public hit tracker.
    pub fn public_tracked_count(&self) -> usize {
        self.public_tracker.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    fn record_public_hit(&self, region: &str, key: &str) -> bool {
        self.record_public_hit_at(region, key, Instant::now())
    }

    pub(crate) fn record_public_hit_at(&self, region: &str, key: &str, now: Instant) -> bool {
        if !self.public_enabled() {
            return false;
        }
        self.public_tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_at(region, key, now, self.public_hits)
    }

    /// Returns the effective `(origin, mild)` of the currently running job if
    /// it matches `(region, key)`, incorporating any in-flight promotion.
    fn running_effective(&self, region: &str, key: &str, origin: Origin, mild: bool) -> (Origin, bool) {
        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        match &q.running {
            Some(r) if r.region == region && r.key == key => (
                if r.promoted_internal { Origin::Internal } else { origin },
                if r.promoted_wide { false } else { mild },
            ),
            _ => (origin, mild),
        }
    }

    /// Atomically checks whether `(region, key)` is currently running or queued
    /// under `self.queue`.
    /// - `Some(true)`: exact `profile_key` is running or queued (upgrading it
    ///   in place when `origin == Origin::Internal` or `!mild`).
    /// - `Some(false)`: a different profile currently occupies this hash in the
    ///   runner (collision).
    /// - `None`: `(region, key)` is neither running nor queued.
    fn try_upgrade_preparing(&self, region: &str, key: &str, profile_key: &Value, mild: bool, origin: Origin) -> Option<bool> {
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(r) = q.running.as_mut()
            && r.region == region
            && r.key == key
        {
            if r.profile_key != *profile_key {
                return Some(false);
            }
            if origin == Origin::Internal {
                r.promoted_internal = true;
            }
            if !mild {
                r.promoted_wide = true;
            }
            return Some(true);
        }
        if let Some(pos) = q.jobs.iter().position(|j| j.cache.region == region && j.key == key) {
            if weights::Profile::of(q.jobs[pos].cache.g, "", &q.jobs[pos].params).key() != *profile_key {
                return Some(false);
            }
            let upgrade_origin = origin == Origin::Internal && q.jobs[pos].origin == Origin::Public;
            let upgrade_wide = !mild && q.jobs[pos].mild;
            if upgrade_origin || upgrade_wide {
                let mut job = q.jobs.remove(pos).unwrap();
                if upgrade_origin {
                    job.origin = Origin::Internal;
                }
                if upgrade_wide {
                    job.mild = false;
                }
                Self::insert_job(&mut q.jobs, job);
            }
            return Some(true);
        }
        None
    }

    fn insert_job(jobs: &mut VecDeque<Job>, job: Job) {
        let prio = job.priority();
        let pos = jobs.iter().position(|j| j.priority() > prio).unwrap_or(jobs.len());
        jobs.insert(pos, job);
    }

    /// If `job` is a public job promoted to internal while running (and the
    /// runner is not stopping), re-queues it as `Origin::Internal` and returns
    /// `None`; otherwise returns `Some(job)` unchanged.
    fn try_requeue_promoted_internal(&self, q: &mut Queue, mut job: Job, defer: bool) -> Option<Job> {
        if job.origin == Origin::Public && q.running.as_ref().is_some_and(|r| r.promoted_internal) && !self.stop.load(Ordering::Relaxed) {
            if let Some(r) = q.running.take()
                && r.promoted_wide
            {
                job.mild = false;
            }
            let now = Instant::now();
            job.origin = Origin::Internal;
            job.queued = now;
            job.ready = if defer { now + DEFER_FOR } else { now };
            Self::insert_job(&mut q.jobs, job);
            None
        } else {
            Some(job)
        }
    }

    fn work(self: Arc<Self>) {
        loop {
            let job = {
                let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = Instant::now();
                    if let Some(i) = q.jobs.iter().position(|j| j.ready <= now) {
                        let job = q.jobs.remove(i).unwrap();
                        q.running = Some(Running {
                            region: job.cache.region.clone(),
                            key: job.key.clone(),
                            profile_key: weights::Profile::of(job.cache.g, "", &job.params).key(),
                            promoted_internal: false,
                            promoted_wide: false,
                        });
                        break job;
                    }
                    let wait = q.jobs.iter().map(|j| j.ready.saturating_duration_since(now)).min().unwrap_or(DEFER_FOR);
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
                        return Made::Refused(job.origin, "deferral expired before start".into());
                    }
                    let probe = self.probe.lock().unwrap_or_else(PoisonError::into_inner).clone();
                    match probe(job.cache.pool.topology().n_arcs() as u64) {
                        Ok(()) => job.cache.make(&job.key, &job.params, job.mild, job.origin, self.keep_free, &stop),
                        Err(why) => Made::Deferred(why),
                    }
                })
            }))
            .unwrap_or_else(|_| {
                job.cache.discard(&job.key);
                Made::Failed("panicked".into())
            });
            match made {
                Made::Deferred(why) => {
                    job.cache.deferred(&why);
                    if job.queued.elapsed() < MAX_DEFER && !self.stop.load(Ordering::Relaxed) {
                        // Read in-flight promotion flags and clear `q.running` atomically
                        // under the same mutex so no promotion can be lost on re-queue.
                        let mut job = job;
                        job.ready = (Instant::now() + DEFER_FOR).min(job.queued + MAX_DEFER);
                        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(r) = q.running.take() {
                            if r.promoted_internal {
                                job.origin = Origin::Internal;
                            }
                            if r.promoted_wide {
                                job.mild = false;
                            }
                        }
                        Self::insert_job(&mut q.jobs, job);
                    } else if job.origin == Origin::Public {
                        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(job) = self.try_requeue_promoted_internal(&mut q, job, true) {
                            drop(q);
                            // Record refusal under `Origin::Public` so a public deferral expiry
                            // never poisons internal `s.tried`.
                            job.cache
                                .finished(&job.key, Origin::Public, Made::Refused(Origin::Public, format!("deferral expired: {why}")));
                            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                            if self.try_requeue_promoted_internal(&mut q, job, true).is_some() {
                                q.running = None;
                            }
                        }
                    } else {
                        job.cache
                            .finished(&job.key, job.origin, Made::Refused(job.origin, format!("deferral expired: {why}")));
                        self.queue.lock().unwrap_or_else(PoisonError::into_inner).running = None;
                    }
                }
                Made::Refused(Origin::Public, why) => {
                    // Never poison internal `s.tried` with a public-only refusal.
                    // If an internal caller promoted this running public job mid-flight,
                    // atomically re-queue it once as `Origin::Internal` instead.
                    let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(job) = self.try_requeue_promoted_internal(&mut q, job, false) {
                        drop(q);
                        job.cache.finished(&job.key, Origin::Public, Made::Refused(Origin::Public, why));
                        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        if self.try_requeue_promoted_internal(&mut q, job, false).is_some() {
                            q.running = None;
                        }
                    }
                }
                Made::Done { seconds, bytes, origin } => {
                    let (promoted_internal, promoted_wide) = {
                        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        q.running.as_ref().map_or((false, false), |r| (r.promoted_internal, r.promoted_wide))
                    };
                    let final_origin = if promoted_internal { Origin::Internal } else { origin };
                    if promoted_internal || promoted_wide {
                        job.cache.promote_entry(&job.key, promoted_internal, promoted_wide);
                    }
                    job.cache.finished(
                        &job.key,
                        final_origin,
                        Made::Done {
                            seconds,
                            bytes,
                            origin: final_origin,
                        },
                    );
                    // Catch any promotion that landed between `finished()` and clearing `q.running`.
                    let late = {
                        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        q.running.take().map(|r| (r.promoted_internal, r.promoted_wide))
                    };
                    if let Some((pi, pw)) = late
                        && (pi || pw)
                    {
                        job.cache.promote_entry(&job.key, pi, pw);
                    }
                }
                other => {
                    let origin = match &other {
                        Made::Refused(o, _) => *o,
                        _ => job.origin,
                    };
                    job.cache.finished(&job.key, origin, other);
                    self.queue.lock().unwrap_or_else(PoisonError::into_inner).running = None;
                }
            }
            self.wake.notify_all();
        }
    }

    /// Queues `key` for `cache`, or why not: stopped, disabled, a full queue,
    /// or the hour's customizations all made. A key queued or running already
    /// counts as queued (and upgrades priority if an internal or wide caller
    /// asks for an already-queued public or mild job).
    fn enqueue(&self, cache: &Arc<Cache>, key: &str, params: &Params, profile_key: &Value, mild: bool, origin: Origin) -> Result<(), &'static str> {
        if self.stop.load(Ordering::Relaxed) {
            return Err("stopping");
        }
        if origin == Origin::Public && !self.public_enabled() {
            return Err("public customization is disabled");
        }
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if Self::holds(&q, &cache.region, key) {
            if !Self::holds_profile(&q, &cache.region, key, profile_key) {
                return Err("another profile occupies this queued hash");
            }
            if let Some(r) = q.running.as_mut()
                && r.region == cache.region
                && r.key == key
            {
                if origin == Origin::Internal {
                    r.promoted_internal = true;
                }
                if !mild {
                    r.promoted_wide = true;
                }
                return Ok(());
            }
            if let Some(pos) = q.jobs.iter().position(|j| j.cache.region == cache.region && j.key == key) {
                let upgrade_origin = origin == Origin::Internal && q.jobs[pos].origin == Origin::Public;
                let upgrade_wide = !mild && q.jobs[pos].mild;
                if upgrade_origin || upgrade_wide {
                    let mut job = q.jobs.remove(pos).unwrap();
                    if upgrade_origin {
                        job.origin = Origin::Internal;
                    }
                    if upgrade_wide {
                        job.mild = false;
                    }
                    Self::insert_job(&mut q.jobs, job);
                }
            }
            return Ok(());
        }
        if q.jobs.len() >= QUEUE {
            return Err("the queue is full");
        }
        if origin == Origin::Public && q.jobs.iter().filter(|j| j.origin == Origin::Public).count() >= PUBLIC_QUEUE {
            return Err("the public customization queue is full");
        }
        let hour = Duration::from_secs(3600);
        while q.accepted.front().is_some_and(|a| a.at.elapsed() >= hour) {
            q.accepted.pop_front();
        }
        if q.accepted.len() >= self.per_hour {
            return Err("this hour's customizations are made");
        }
        if origin == Origin::Public && q.accepted.iter().filter(|a| a.origin == Origin::Public).count() >= self.public_per_hour {
            return Err("this hour's public customizations are made");
        }
        if origin == Origin::Public && mild && q.accepted.iter().filter(|a| a.origin == Origin::Public && a.mild).count() >= self.public_mild_per_hour {
            return Err("this hour's public customizations for mild profiles are made");
        }
        if mild && q.accepted.iter().filter(|a| a.mild).count() >= mild_per_hour(self.per_hour) {
            return Err("this hour's customizations for mild profiles are made; the rest are kept for wide ones");
        }
        let now = Instant::now();
        q.accepted.push_back(Accepted { at: now, mild, origin });
        Self::insert_job(
            &mut q.jobs,
            Job {
                cache: cache.clone(),
                mild,
                origin,
                key: key.to_string(),
                params: params.clone(),
                queued: now,
                ready: now,
            },
        );
        self.wake.notify_all();
        Ok(())
    }

    fn holds(q: &Queue, region: &str, key: &str) -> bool {
        q.running.as_ref().is_some_and(|r| r.region == region && r.key == key) || q.jobs.iter().any(|j| j.cache.region == region && j.key == key)
    }

    fn holds_profile(q: &Queue, region: &str, hash: &str, key: &Value) -> bool {
        q.running.as_ref().is_some_and(|r| r.region == region && r.key == hash && r.profile_key == *key)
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
        q.jobs.iter().filter(|j| j.cache.region == region).count() + usize::from(q.running.as_ref().is_some_and(|r| r.region == region))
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
    /// The file is in the cache, recorded under `origin`.
    Done {
        seconds: f64,
        bytes: u64,
        origin: Origin,
    },
    /// Cached already, or stopped: nothing to say.
    Nothing,
    /// Refused under `Origin` (disk, cache isolation, or expiry).
    Refused(Origin, String),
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
    /// Who created this file; public jobs may never evict internal entries.
    origin: Origin,
}

#[derive(Default)]
struct Entries {
    list: Vec<Entry>,
    tick: u64,
}

#[derive(Default)]
struct Status {
    made: u64,
    public_made: u64,
    deferred: u64,
    last_deferred: Option<String>,
    refused: u64,
    public_refused: u64,
    failed: u64,
    /// Keys refused (internal) or failed (all): when, and for how long they
    /// aren't asked again (`RETRY_AFTER`, `RETRY_FAILED`).
    tried: HashMap<String, (Instant, Duration)>,
    /// Keys refused for public callers: bounded (`MAX_PUBLIC_TRACKED`) so
    /// public spam neither grows unboundedly nor suppresses internal callers.
    public_tried: HashMap<String, (Instant, Duration, u64)>,
    public_tried_tick: u64,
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

/// Reads the `"origin"` tag from a customized weights file's metadata section.
/// Files without an origin tag (including those written by earlier versions)
/// load as `Origin::Internal`.
fn read_origin(path: &Path) -> Origin {
    let Ok(secs) = sidewinder_core::sections::MappedSections::open(path, weights::MAGIC) else {
        return Origin::Internal;
    };
    let Some(bytes) = secs.get("meta") else {
        return Origin::Internal;
    };
    let Ok(meta) = serde_json::from_slice::<Value>(bytes) else {
        return Origin::Internal;
    };
    match meta["origin"].as_str() {
        Some("public") => Origin::Public,
        _ => Origin::Internal,
    }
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
            anyhow::bail!("customizer requires downward topology in .hier (rebuild without --no-down)");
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
        let mut found: Vec<(std::time::SystemTime, Arc<Pooled>, u64, Origin)> = Vec::new();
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
                    let origin = read_origin(&p);
                    found.push((meta.modified()?, Arc::new(w), meta.len(), origin));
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
        // Keep internal files ahead of public files when trimming down to `files`.
        found.sort_by_key(|f| (f.3 == Origin::Public, std::cmp::Reverse(f.0)));
        for (_, w, _, _) in found.drain(files.min(found.len())..) {
            std::fs::remove_file(&w.path)?;
            removed.push(format!("{}: over {files} files", w.path.display()));
        }
        found.sort_by_key(|f| f.0);
        let mut entries = Entries::default();
        for (_, pooled, bytes, origin) in found {
            entries.tick += 1;
            entries.list.push(Entry {
                pooled,
                used: entries.tick,
                last: None,
                bytes,
                mild: false,
                origin,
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

    pub fn public_len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .filter(|e| e.origin == Origin::Public)
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether public callers may promote or prepare profiles on this cache's runner.
    pub fn public_enabled(&self) -> bool {
        self.runner.public_enabled()
    }

    /// The origin recorded for cached hash `key`, if loaded.
    pub fn origin_of(&self, key: &str) -> Option<Origin> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .find(|e| e.pooled.key_hash == key)
            .map(|e| e.origin)
    }

    fn promote_entry(&self, key: &str, to_internal: bool, to_wide: bool) {
        let mut e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(x) = e.list.iter_mut().find(|x| x.pooled.key_hash == key) {
            if to_internal {
                x.origin = Origin::Internal;
            }
            if to_wide {
                x.mild = false;
            }
        }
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
        self.has_profile_key(hash, &weights::Profile::of(self.g, "", p).key())
    }

    fn has_profile_key(&self, hash: &str, key: &Value) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .any(|e| e.pooled.key_hash == hash && e.pooled.key == *key)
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

    /// Whether an incoming job of `(origin, mild)` may evict `entry`.
    /// Public jobs may never evict internal files; internal jobs may evict
    /// public files (wide or mild) and follow the wide-over-mild rule among
    /// internal files.
    fn can_evict(entry: &Entry, origin: Origin, mild: bool) -> bool {
        match origin {
            Origin::Public => entry.origin == Origin::Public && (!mild || entry.mild),
            Origin::Internal => entry.origin == Origin::Public || !mild || entry.mild,
        }
    }

    /// The file a new one would evict: an eligible idle file, if the cache is
    /// full (its key and bytes); Err if no eligible file exists or every
    /// eligible file was used within `IN_USE`. Internal customizations evict
    /// idle public files (LRU) before idle internal files (LRU); public
    /// customizations never evict internal files.
    fn room(&self, mild: bool, origin: Origin) -> Result<Option<(String, u64)>, String> {
        let e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if e.list.len() < self.files {
            return Ok(None);
        }
        let eligible: Vec<&Entry> = e.list.iter().filter(|x| Self::can_evict(x, origin, mild)).collect();
        if eligible.is_empty() {
            return match (origin, mild) {
                (Origin::Public, false) => Err(format!("all {} files are internal profiles', kept from a public one", self.files)),
                (Origin::Public, true) => Err(format!("all {} files are internal or wide profiles', kept from a mild public one", self.files)),
                (Origin::Internal, true) => Err(format!("all {} files are wide profiles', kept from a mild one", self.files)),
                (Origin::Internal, false) => Err("cache holds 0 files".into()),
            };
        }
        let in_use = Duration::from_millis(self.in_use_ms.load(Ordering::Relaxed));
        let Some(x) = eligible
            .into_iter()
            .filter(|x| x.last.is_none_or(|t| t.elapsed() >= in_use))
            .min_by_key(|x| (x.origin == Origin::Internal, x.used))
        else {
            return Err(format!("all eligible files used in the last {} s", in_use.as_secs()));
        };
        Ok(Some((x.pooled.key_hash.clone(), x.bytes)))
    }

    /// Whether `key` is in a refusal or failure cooldown for `origin`.
    fn is_tried(&self, key: &str, origin: Origin) -> bool {
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        s.tried.retain(|_, (at, wait)| at.elapsed() < *wait);
        if s.tried.contains_key(key) {
            return true;
        }
        if origin == Origin::Public {
            s.public_tried.retain(|_, (at, wait, _)| at.elapsed() < *wait);
            if s.public_tried.contains_key(key) {
                return true;
            }
        }
        false
    }

    /// Forgets a refused or failed key for `wait`.
    fn refuse(&self, key: &str, origin: Origin, wait: Duration, failed: bool) {
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if failed {
            s.failed += 1;
            s.tried.insert(key.to_string(), (now, wait));
            return;
        }
        s.refused += 1;
        match origin {
            Origin::Internal => {
                s.tried.insert(key.to_string(), (now, wait));
            }
            Origin::Public => {
                s.public_refused += 1;
                s.public_tried_tick += 1;
                let tick = s.public_tried_tick;
                if !s.public_tried.contains_key(key) && s.public_tried.len() >= MAX_PUBLIC_TRACKED {
                    s.public_tried.retain(|_, (at, w, _)| at.elapsed() < *w);
                    if s.public_tried.len() >= MAX_PUBLIC_TRACKED
                        && let Some(oldest) = s.public_tried.iter().min_by_key(|(_, (_, _, u))| *u).map(|(k, _)| k.clone())
                    {
                        s.public_tried.remove(&oldest);
                    }
                }
                s.public_tried.insert(key.to_string(), (now, wait, tick));
            }
        }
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
        self.request_with_origin(key, p, mild, Origin::Internal)
    }

    /// Requests `p`'s own weights with explicit `mild` class and `origin`
    /// isolation class (`Origin::Internal` or `Origin::Public`).
    pub fn request_with_origin(self: &Arc<Self>, key: &str, p: &Params, mild: bool, origin: Origin) -> bool {
        if origin == Origin::Public && !self.public_enabled() {
            return false;
        }
        let profile_key = weights::Profile::of(self.g, "", p).key();
        if self.has_profile_key(key, &profile_key) {
            if origin == Origin::Internal {
                self.promote_entry(key, true, !mild);
            }
            return true;
        }
        if self.has(key) {
            return false; // A different complete key occupies this hash.
        }
        if let Some(same_profile) = self.runner.try_upgrade_preparing(&self.region, key, &profile_key, mild, origin) {
            return same_profile;
        }
        // Re-check cache in case the running job published right before
        // `try_upgrade_preparing` acquired the queue mutex.
        if self.has_profile_key(key, &profile_key) {
            if origin == Origin::Internal {
                self.promote_entry(key, true, !mild);
            }
            return true;
        }
        if self.has(key) {
            return false;
        }
        if self.is_tried(key, origin) {
            return false;
        }
        if let Err(why) = self.room(mild, origin) {
            eprintln!("customizer {}: refused {key}: ({}) {why}", self.region, origin.as_str());
            self.refuse(key, origin, RETRY_AFTER, false);
            return false;
        }
        match self.runner.enqueue(self, key, p, &profile_key, mild, origin) {
            Ok(()) => true,
            Err(why) => {
                eprintln!("customizer {}: refused {key}: ({}) {why}", self.region, origin.as_str());
                self.refuse(key, origin, RETRY_AFTER, false);
                false
            }
        }
    }

    /// Records one qualifying public hit for `p`; once hits reach
    /// `Settings::public_hits` within `PUBLIC_HIT_WINDOW`, enqueues a public
    /// customization job.
    pub fn record_public_hit(self: &Arc<Self>, key: &str, p: &Params, mild: bool) -> bool {
        if !self.public_enabled() {
            return false;
        }
        let profile_key = weights::Profile::of(self.g, "", p).key();
        if self.has_profile_key(key, &profile_key) {
            return true;
        }
        if self.has(key) {
            return false;
        }
        if let Some(same_profile) = self.runner.try_upgrade_preparing(&self.region, key, &profile_key, mild, Origin::Public) {
            return same_profile;
        }
        if self.has_profile_key(key, &profile_key) {
            return true;
        }
        if self.has(key) {
            return false;
        }
        if self.is_tried(key, Origin::Public) {
            return false;
        }
        if !self.runner.record_public_hit(&self.region, key) {
            return false;
        }
        self.request_with_origin(key, p, mild, Origin::Public)
    }

    /// Makes `key`'s file (on the runner's pool): Done, or why not.
    fn make(&self, key: &str, params: &Params, mild: bool, origin: Origin, keep_free: u64, stop: &(dyn Fn() -> bool + Sync)) -> Made {
        // Pick up any promotion that landed after dequeue and before room/eviction checks.
        let (origin, mild) = self.runner.running_effective(&self.region, key, origin, mild);
        if self.has_profile(key, params) {
            return Made::Nothing;
        }
        if self.has(key) {
            return Made::Refused(origin, "a different profile occupies this hash".into());
        }
        let started = Instant::now();
        let profile = weights::Profile::of(self.g, "custom", params);
        if profile.key_hash() != key {
            return Made::Failed(format!("key {} for {key}", profile.key_hash()));
        }
        let Some(down) = self.pool.down.as_deref() else {
            return Made::Failed("customizer requires downward topology in .hier (rebuild without --no-down)".into());
        };
        let topology = self.pool.topology().clone();
        let need = 4 * topology.n_arcs() as u64 + (1 << 20);
        let required = need.saturating_add(keep_free);
        // Room and disk check first so a doomed build doesn't burn CPU. Only
        // pre-evict before customization when disk space actually requires
        // reclaiming the victim up front; otherwise keep warm files intact
        // until customization completes and is ready to write.
        let evict = match self.room(mild, origin) {
            Ok(e) => e,
            Err(why) => return Made::Refused(origin, why),
        };
        let free = match free_bytes(&self.dir) {
            Ok(f) => f,
            Err(e) => return Made::Failed(format!("{e:#}")),
        };
        let potential_free = evict.as_ref().map_or(0, |e| e.1);
        if free.saturating_add(potential_free) < required {
            return Made::Refused(origin, "not enough disk after customization and reserve".into());
        }
        if free < required {
            if let Some((old, _)) = evict
                && let Err(why) = self.evict(&old, origin, mild)
            {
                return Made::Refused(origin, why);
            }
            // Only the filesystem knows whether the unlinked mapping freed disk.
            match free_bytes(&self.dir) {
                Ok(free) if free >= required => {}
                Ok(_) => return Made::Refused(origin, "not enough disk actually freed after eviction".into()),
                Err(e) => return Made::Failed(format!("{e:#}")),
            }
        }
        let Some(c) = weights::customize_until(self.g, &topology, down, &profile, stop) else {
            return Made::Nothing;
        };
        if stop() {
            return Made::Nothing;
        }
        // Re-read running promotion flags before eviction and persisting
        // metadata so an in-flight promotion to `Internal` applies to both.
        let (origin, mild) = self.runner.running_effective(&self.region, key, origin, mild);
        let evict = match self.room(mild, origin) {
            Ok(e) => e,
            Err(why) => return Made::Refused(origin, why),
        };
        let free = match free_bytes(&self.dir) {
            Ok(f) => f,
            Err(e) => return Made::Failed(format!("{e:#}")),
        };
        let potential_free = evict.as_ref().map_or(0, |e| e.1);
        if free.saturating_add(potential_free) < required {
            return Made::Refused(origin, "not enough disk after customization and reserve".into());
        }
        if let Some((old, _)) = evict {
            if let Err(why) = self.evict(&old, origin, mild) {
                return Made::Refused(origin, why);
            }
            // Only the filesystem knows whether the unlinked mapping freed disk.
            match free_bytes(&self.dir) {
                Ok(free) if free >= required => {}
                Ok(_) => return Made::Refused(origin, "not enough disk actually freed after eviction".into()),
                Err(e) => return Made::Failed(format!("{e:#}")),
            }
        }
        let path = self.dir.join(file_name(key));
        let meta = json!({
            "seconds": {"weights": c.seconds[0], "triangles": c.seconds[1], "rounding": c.seconds[2]},
            "threads": rayon::current_num_threads(),
            "version": env!("CARGO_PKG_VERSION"),
            "by": "server",
            "origin": origin.as_str(),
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
            origin,
        });
        drop(e);
        self.changed();
        Made::Done {
            seconds: started.elapsed().as_secs_f64(),
            bytes,
            origin,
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
    fn evict(&self, key: &str, origin: Origin, mild: bool) -> Result<(), String> {
        self.clear_metrics();
        let gone = {
            let mut e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(i) = e.list.iter().position(|x| x.pooled.key_hash == key) else {
                return Err("eviction candidate disappeared".into());
            };
            let x = &e.list[i];
            if !Self::can_evict(x, origin, mild) {
                return Err("eviction candidate is protected from this customization".into());
            }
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
    fn finished(&self, key: &str, origin: Origin, made: Made) {
        match made {
            Made::Done {
                seconds,
                bytes,
                origin: done_origin,
            } => {
                let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
                s.made += 1;
                if done_origin == Origin::Public {
                    s.public_made += 1;
                }
                drop(s);
                eprintln!(
                    "customizer {}: made {key} ({}) in {seconds:.1} s ({:.1} MB); {} of {} files",
                    self.region,
                    done_origin.as_str(),
                    bytes as f64 / 1e6,
                    self.len(),
                    self.files
                );
            }
            Made::Nothing => {}
            Made::Deferred(why) => self.deferred(&why),
            Made::Refused(refused_origin, why) => {
                self.refuse(key, refused_origin, RETRY_AFTER, false);
                eprintln!("customizer {}: refused {key}: ({}) {why}", self.region, refused_origin.as_str());
            }
            Made::Failed(why) => {
                self.refuse(key, origin, RETRY_FAILED, true);
                eprintln!("customizer {}: failed {key}: ({}) {why}", self.region, origin.as_str());
            }
        }
    }

    /// What health says of the region's cache.
    pub fn health(&self) -> Value {
        let s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        json!({
            "files": self.files,
            "cached": self.len(),
            "publicCached": self.public_len(),
            "preparing": self.runner.preparing_count(&self.region),
            "made": s.made,
            "publicMade": s.public_made,
            "deferred": s.deferred,
            "lastDeferred": s.last_deferred,
            "refused": s.refused,
            "publicRefused": s.public_refused,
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
            settings.public_hits,
            settings.public_per_hour,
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
                    let public_note = if runner.public_enabled() {
                        format!("; public on (hits {}, {}/hr)", runner.public_hits(), runner.public_per_hour())
                    } else {
                        String::new()
                    };
                    eprintln!(
                        "customizer {}: on, {} of {files} files cached in {}; {} threads, {:.1} GB kept free{public_note}",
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
        let runner = Runner::start_with(1, 0, usize::MAX, None, 0, 0, None).unwrap();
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
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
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
            origin: Origin::Internal,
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
        let (candidate, _) = cache.room(false, Origin::Internal).unwrap().unwrap();
        let handles = cache.profiles();
        let potentials = handles[0].potentials.clone();
        let mapping = Arc::downgrade(potentials.mapping().unwrap());
        drop(handles);
        cache.set_in_use(IN_USE);
        cache.touch(&potentials);
        drop(potentials);
        assert!(cache.evict(&candidate, Origin::Internal, false).is_err(), "a touch after room() protects it");
        cache.set_in_use(Duration::ZERO);
        let handles = cache.profiles();
        assert!(cache.evict(&candidate, Origin::Internal, false).is_err(), "a pooled handle protects it");
        let potentials = handles[0].potentials.clone();
        drop(handles);
        assert!(cache.evict(&candidate, Origin::Internal, false).is_err(), "a search's potential protects it");
        let held_mapping = potentials.mapping().unwrap().clone();
        drop(potentials);
        assert!(
            cache.evict(&candidate, Origin::Internal, false).is_err(),
            "mapped disk cannot count as reclaimed"
        );
        assert!(cache.dir.join(file_name(&hash)).exists());
        drop(held_mapping);
        assert!(cache.evict(&candidate, Origin::Internal, false).is_ok());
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

    #[test]
    fn cancelled_or_panicked_customization_preserves_existing_cached_file() {
        let (cache, dir) = fixture("deferred-evict");
        let a = wide();
        let hash_a = Profile::of(cache.g, "", &a).key_hash();
        let path_a = cache.dir.join(file_name(&hash_a));
        assert!(cache.request(&hash_a, &a));
        wait_for(|| !cache.preparing(&hash_a));
        assert!(cache.has_profile(&hash_a, &a));
        assert!(path_a.exists());

        // 1. A panic during customize_until on a full 1-slot cache must leave A cached and on disk.
        let mut b = wide();
        b.vibrant_factor *= 1.1;
        let hash_b = Profile::of(cache.g, "", &b).key_hash();
        cache.runner.panic_next.store(true, Ordering::Relaxed);
        assert!(cache.request(&hash_b, &b));
        wait_for(|| !cache.preparing(&hash_b));
        assert_eq!(cache.health()["failed"], 1);
        assert!(cache.has_profile(&hash_a, &a), "panicked build must not evict warm profile");
        assert!(path_a.exists(), "panicked build must keep existing .w file on disk");
        assert!(!cache.has(&hash_b));

        // 2. Shutdown cancellation during customize_until on a full 1-slot cache must also keep A intact.
        let mut c = wide();
        c.vibrant_factor *= 1.2;
        let hash_c = Profile::of(cache.g, "", &c).key_hash();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let go_rx = Mutex::new(go_rx);
        *cache.runner.at_level.lock().unwrap() = Some(Arc::new(move || {
            let _ = entered_tx.send(());
            let _ = go_rx.lock().unwrap().recv();
        }));
        assert!(cache.request(&hash_c, &c));
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(cache.has_profile(&hash_a, &a), "warm profile stays cached while replacement builds");
        assert!(path_a.exists(), "warm .w file stays on disk while replacement builds");

        let r = cache.runner.clone();
        let stopping = std::thread::spawn(move || r.shutdown(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(20));
        *cache.runner.at_level.lock().unwrap() = None;
        drop(go_tx);
        stopping.join().unwrap();

        assert!(cache.has_profile(&hash_a, &a), "cancelled build must not evict warm profile");
        assert!(path_a.exists(), "cancelled build must keep existing .w file on disk");
        assert!(!cache.has(&hash_c));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expired_deferred_public_job_promoted_to_internal_requeues_instead_of_expiring() {
        let dir = std::env::temp_dir().join(format!("sidewinder-m6-review-defer-promo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = town();
        let pool = write_pool(g, &dir.join("map"), &["safer", "direct"]);
        let runner = Runner::start_with(1, 0, usize::MAX, None, 0, 1, None).unwrap();
        let (probe_in_tx, probe_in_rx) = std::sync::mpsc::channel();
        let (probe_go_tx, probe_go_rx) = std::sync::mpsc::channel();
        let probe_go_rx = Mutex::new(probe_go_rx);
        let first_probe = std::sync::atomic::AtomicBool::new(true);
        *runner.probe.lock().unwrap() = Arc::new(move |_| {
            if first_probe.swap(false, Ordering::SeqCst) {
                let _ = probe_in_tx.send(());
                let _ = probe_go_rx.lock().unwrap().recv();
                return Err("transient pressure".into());
            }
            Ok(())
        });
        let (cache, _) = Cache::open("review", &dir.join("cache"), 2, g, pool, runner, Default::default()).unwrap();
        cache.set_in_use(Duration::ZERO);

        let p = wide();
        let hash = Profile::of(cache.g, "", &p).key_hash();
        // Queue a public job whose deferral window expires while paused inside the probe.
        let now = Instant::now();
        let deadline = now + Duration::from_millis(250);
        {
            let mut q = cache.runner.queue.lock().unwrap();
            q.jobs.push_back(Job {
                cache: cache.clone(),
                mild: true,
                origin: Origin::Public,
                key: hash.clone(),
                params: p.clone(),
                queued: deadline - MAX_DEFER,
                ready: now,
            });
            cache.runner.wake.notify_all();
        }
        probe_in_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        // Wait for MAX_DEFER to elapse, then promote the running public job to internal wide.
        if let Some(rem) = (deadline + Duration::from_millis(10)).checked_duration_since(Instant::now()) {
            std::thread::sleep(rem);
        }
        assert!(cache.request(&hash, &p), "internal caller promotes running public job");
        probe_go_tx.send(()).unwrap();

        // Must re-queue as Origin::Internal (wide) instead of expiring!
        wait_for(|| {
            let q = cache.runner.queue.lock().unwrap();
            q.running.is_none() && q.jobs.iter().any(|j| j.key == hash)
        });
        {
            let mut q = cache.runner.queue.lock().unwrap();
            let job = q.jobs.iter_mut().find(|j| j.key == hash).unwrap();
            assert_eq!(job.origin, Origin::Internal);
            assert!(!job.mild);
            job.ready = Instant::now();
            cache.runner.wake.notify_all();
        }
        wait_for(|| !cache.preparing(&hash));
        assert!(cache.has_profile(&hash, &p));
        assert_eq!(cache.origin_of(&hash), Some(Origin::Internal));
        assert_eq!(cache.health()["refused"], 0);
        assert_eq!(cache.health()["publicRefused"], 0);

        cache.runner.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
