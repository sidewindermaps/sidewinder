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
//! - **The runner:** dedicated worker lanes for scalar `.w` builds and
//!   (when `--customize-tt` is enabled on at least one region) turn-table `.tt`
//!   builds, each on a small rayon pool whose threads run at the lowest
//!   priority (`SCHED_IDLE` and nice 19 on Linux, background on macOS), so a
//!   multi-minute `.tt` build never blocks an incoming scalar `.w` build and
//!   disabled setups spawn zero extra `.tt` threads. Each lane has its own
//!   bounded queue (`QUEUE` / `TT_QUEUE`), one entry per region and weights
//!   key: a key already queued or running isn't queued again. At most
//!   `per_hour` new scalar ones (and `tt_per_hour` new `.tt` ones) an hour on
//!   the whole server. By default (`public_hits == 0`), only internal keys ask
//!   for them; when `public_hits > 0`, eligible public keys may queue profiles
//!   directly via `POST /v1/profiles/prepare` or promote repeated profiles via
//!   qualifying `/v1/route` hits within isolated public hourly, mild, queue,
//!   priority, and cache-eviction limits.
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
use sidewinder_core::hierarchy::pool::{Pooled, PooledTurnTable};
use sidewinder_core::hierarchy::turn_table::{self, TurnTable};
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
/// Turn-table `.tt` customizations waiting at once, over every region
/// (isolated from scalar `.w` `QUEUE` so `.tt` jobs never crowd out `.w`).
pub const TT_QUEUE: usize = 4;
/// Most waiting `.tt` queue slots public customizations may occupy at once,
/// leaving at least half of `TT_QUEUE` reserved for internal `.tt` jobs.
pub const TT_PUBLIC_QUEUE: usize = 2;
/// Maximum distinct `(region, key_hash)` entries kept in the rolling public
/// hit tracker and public refusal cooldown tables.
pub const MAX_PUBLIC_TRACKED: usize = 256;
/// Rolling window over which qualifying public hits accumulate toward
/// `Settings::public_hits`.
pub const PUBLIC_HIT_WINDOW: Duration = Duration::from_secs(3600);
/// Cap on exact timestamps retained per tracked public hit entry.
const MAX_PUBLIC_TIMESTAMPS: usize = 256;
/// The most scalar `.w` files a region's cache may be set to keep.
pub const MAX_FILES: usize = 16;
/// The most turn-table `.tt` files a region's cache may be set to keep.
pub const MAX_TT_FILES: usize = 8;
/// A key refused (the disk, a full queue, the hour's cap, every file in
/// use) isn't asked again for this long.
pub const RETRY_AFTER: Duration = Duration::from_secs(600);
/// A key whose customization failed (or panicked) isn't tried again for this long.
pub const RETRY_FAILED: Duration = Duration::from_secs(3600);
/// A cached scalar `.w` file used this recently is never evicted for a new one.
pub const IN_USE: Duration = Duration::from_secs(600);
/// A cached turn-table `.tt` file used this recently is never evicted for a new one.
pub const TT_IN_USE: Duration = Duration::from_secs(1800);
/// New scalar customizations an hour on the whole server, by default.
pub const PER_HOUR: usize = 6;
/// New turn-table `.tt` customizations an hour on the whole server, by default.
pub const TT_PER_HOUR: usize = 2;
/// Default Stage (b) frontal + contribution-block RAM cap in MiB on live hosts.
pub const DEFAULT_TT_FRONTAL_MB: usize = 384;
/// Minimum allowed `--customize-tt-frontal-mb`.
pub const MIN_TT_FRONTAL_MB: usize = 64;
/// Maximum allowed `--customize-tt-frontal-mb`.
pub const MAX_TT_FRONTAL_MB: usize = 2048;
/// Minimum elapsed milliseconds between cooperative mid-build `rebuild.lock`
/// probes inside a `.tt` customization.
const TT_LOCK_CHECK_INTERVAL_MS: u64 = 10_000;
/// A custom profile's long leg whose first search (its own, before Direct's
/// reference and the detour cap's retries, which its own weights don't
/// speed up) settles this many directions or more asks for the profile's
/// own weights when it's done, by default. On Missouri, Safer with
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

/// Effective hourly `.tt` customization budget for public callers
/// (`Capability::CUSTOMIZE`).
///
/// Disabled (`0`) when `configured == 0` or `tt_per_hour <= 1`, so internal
/// callers always retain at least one guaranteed `.tt` slot per hour whenever
/// `tt_per_hour >= 1`.
pub fn tt_public_per_hour(tt_per_hour: usize, configured: usize) -> usize {
    if configured == 0 || tt_per_hour <= 1 {
        return 0;
    }
    configured.min(tt_per_hour - 1)
}

/// Active runner queue state for a `.tt` customization job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtJobState {
    Queued,
    Building,
}

/// Why custom `.tt` preparation is disabled on a target region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtDisabledReason {
    CustomTtDisabled,
    NoDownTopology,
}

impl TtDisabledReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::CustomTtDisabled => "custom_tt_disabled",
            Self::NoDownTopology => "no_down_topology",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::CustomTtDisabled => "On-demand turn-table customization is not enabled on this server.",
            Self::NoDownTopology => "Turn-table customization requires a hierarchy with downward topology (rebuild without --no-down).",
        }
    }
}

/// Machine-readable refusal reason for `POST /v1/profiles/prepare {"turnTable": true}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtRefusal {
    NotInPlan,
    PublicDisabled,
    NotCustom,
    QueueFull,
    HourlyLimit,
    PublicLimit,
    CacheFull,
    InUse,
    DiskFull,
    Cooldown,
    FailedCooldown,
    HashCollision,
}

impl TtRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotInPlan => "not_in_plan",
            Self::PublicDisabled => "public_disabled",
            Self::NotCustom => "not_custom",
            Self::QueueFull => "queue_full",
            Self::HourlyLimit => "hourly_limit",
            Self::PublicLimit => "public_limit",
            Self::CacheFull => "cache_full",
            Self::InUse => "in_use",
            Self::DiskFull => "disk_full",
            Self::Cooldown => "cooldown",
            Self::FailedCooldown => "failed_cooldown",
            Self::HashCollision => "hash_collision",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::NotInPlan => "Your plan doesn't include Custom profile acceleration.",
            Self::PublicDisabled => "Public turn-table customization is not enabled on this server.",
            Self::NotCustom => "On-demand turn-table customization is only available for custom profiles.",
            Self::QueueFull => "The turn-table customization queue is full. Try again later.",
            Self::HourlyLimit => "This hour's turn-table customization limit has been reached. Try again later.",
            Self::PublicLimit => "This hour's public turn-table customization limit has been reached. Try again later.",
            Self::CacheFull => "All turn-table cache slots are held by internal profiles. Try again later.",
            Self::InUse => "All cached turn-tables are in active use. Try again later.",
            Self::DiskFull => "Not enough free disk space to build a turn-table right now.",
            Self::Cooldown => "This profile's turn-table was refused recently. Try again in a few minutes.",
            Self::FailedCooldown => "This profile's turn-table customization failed recently. Try again later.",
            Self::HashCollision => "Another profile currently occupies this turn-table cache key.",
        }
    }
}

/// Per-region result of preparing or inspecting a `.tt` turn-table sidecar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtRequestOutcome {
    Ready,
    Building,
    Queued,
    Refused(TtRefusal),
    Disabled(TtDisabledReason),
}

impl TtRequestOutcome {
    pub fn status_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Building => "building",
            Self::Queued => "queued",
            Self::Refused(_) => "refused",
            Self::Disabled(_) => "disabled",
        }
    }

    /// Aggregation rank: higher number wins across multi-region requests.
    pub fn rank(self) -> u8 {
        match self {
            Self::Ready => 0,
            Self::Building => 1,
            Self::Queued => 2,
            Self::Refused(_) => 3,
            Self::Disabled(_) => 4,
        }
    }

    pub fn reason_and_message(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Refused(r) => Some((r.code(), r.message())),
            Self::Disabled(d) => Some((d.code(), d.message())),
            Self::Ready | Self::Building | Self::Queued => None,
        }
    }
}

/// Conservative upper bound on a scalar `.w` file size on disk.
pub(crate) fn estimated_w_bytes(h: &sidewinder_core::hierarchy::Hierarchy) -> u64 {
    4 * h.n_arcs() as u64 + (1 << 20)
}

/// Conservative upper bound on peak incremental RAM during a scalar `.w` build.
pub(crate) fn estimated_w_mem_bytes(h: &sidewinder_core::hierarchy::Hierarchy) -> u64 {
    (h.n_arcs() as u64).saturating_mul(BYTES_PER_ARC)
}

/// Conservative upper bound on final `.tt` file size (~25% headroom over Europe `direct.tt`).
pub(crate) fn estimated_tt_bytes(h: &sidewinder_core::hierarchy::Hierarchy) -> u64 {
    let n = h.n_states() as u64;
    let m = h.n_arcs() as u64;
    m.saturating_mul(22).saturating_add(n.saturating_mul(12)).saturating_add(16 << 20)
}

/// Conservative upper bound on Stage (b) transient spill peak (~20% headroom over Europe Phase 2).
pub(crate) fn estimated_spill_bytes(h: &sidewinder_core::hierarchy::Hierarchy) -> u64 {
    let m = h.n_arcs() as u64;
    if m < 1_000_000 {
        return 0; // Stage (b) uses in-memory spill below 1M arcs.
    }
    m.saturating_mul(60).saturating_add(64 << 20)
}

/// Conservative upper bound on peak incremental anonymous heap during a Stage (b) `.tt` build.
pub(crate) fn estimated_tt_anon_bytes(g: &Graph, h: &sidewinder_core::hierarchy::Hierarchy, frontal_budget_bytes: u64) -> u64 {
    let n = h.n_states() as u64;
    let e = g.n_edges() as u64;
    e.saturating_mul(8)
        .saturating_add(n.saturating_mul(32))
        .saturating_add(frontal_budget_bytes.max(300 << 20))
}

/// Per-region turn-table cache settings passed to [`Cache::open_with_tt`].
#[derive(Clone, Copy, Debug)]
pub struct TtCacheConfig {
    pub files: usize,
    pub keep_free: Option<u64>,
    pub frontal_mb: usize,
}

impl Default for TtCacheConfig {
    fn default() -> Self {
        Self {
            files: 0,
            keep_free: None,
            frontal_mb: DEFAULT_TT_FRONTAL_MB,
        }
    }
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
    /// Turn-table `.tt` files kept per region (`0..=MAX_TT_FILES`); unlisted or
    /// `0` disables custom `.tt` on that region (default: empty).
    pub tt_files: HashMap<String, usize>,
    /// Maximum new `.tt` customizations per hour across the server (default `TT_PER_HOUR`).
    pub tt_per_hour: usize,
    /// Maximum new public `Capability::CUSTOMIZE` `.tt` customizations per hour
    /// across the server (default `0`, explicit opt-in).
    pub tt_public_per_hour: usize,
    /// Optional stricter free disk floor in bytes preserved after `.tt` + spill;
    /// `None` reuses `keep_free`.
    pub tt_keep_free: Option<u64>,
    /// Stage (b) global frontal + contribution-block RAM cap in MiB
    /// (`MIN_TT_FRONTAL_MB..=MAX_TT_FRONTAL_MB`, default `DEFAULT_TT_FRONTAL_MB`).
    pub tt_frontal_mb: usize,
    /// Opt-in rolling-hour route/matrix hit threshold for internal `.tt`
    /// auto-promotion (`0` = disabled by default).
    pub tt_auto_hits: usize,
    /// Opt-in rolling-hour route/matrix hit threshold for public `CUSTOMIZE`
    /// `.tt` auto-promotion (`0` = disabled by default).
    pub tt_public_auto_hits: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("potentials"),
            files: HashMap::new(),
            keep_free: 50_000_000_000,
            threads: 2,
            per_hour: PER_HOUR,
            lock_file: None,
            memory_margin: 6_000_000_000,
            after_settled: AFTER_SETTLED,
            public_hits: 0,
            public_per_hour: None,
            tt_files: HashMap::new(),
            tt_per_hour: TT_PER_HOUR,
            tt_public_per_hour: 0,
            tt_keep_free: None,
            tt_frontal_mb: DEFAULT_TT_FRONTAL_MB,
            tt_auto_hits: 0,
            tt_public_auto_hits: 0,
        }
    }
}

impl Settings {
    /// The runner's threads by default: a third of the search workers, at
    /// least two (4 on a 12-worker server).
    pub fn threads_for(workers: usize) -> usize {
        (workers / 3).max(2)
    }

    /// Whether any region has scalar `.w` or turn-table `.tt` customization on.
    pub fn any(&self) -> bool {
        self.files.values().any(|&n| n > 0) || self.any_tt()
    }

    /// Whether any region has on-demand `.tt` customization enabled.
    pub fn any_tt(&self) -> bool {
        self.tt_files.values().any(|&n| n > 0)
    }
}

/// Which worker lane executes a customization job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Weights,
    TurnTable,
}

/// Which artifact a runner job builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobKind {
    Weights { mild: bool },
    TurnTable,
}

/// One customization asked for.
struct Job {
    cache: Arc<Cache>,
    kind: JobKind,
    /// Internal jobs outrank public jobs of the same class and may not be
    /// evicted by public jobs.
    origin: Origin,
    key: String,
    params: Params,
    ready: Instant,
    /// Timestamp of this job's first deferral (external lock or memory
    /// pressure). `MAX_DEFER` is measured from here rather than enqueue time
    /// so normal queue wait never expires a fresh job before it starts.
    first_deferred: Option<Instant>,
}

impl Job {
    /// Lower number runs first within its worker lane.
    fn priority(&self) -> u8 {
        match (self.kind, self.origin) {
            (JobKind::Weights { mild: false }, Origin::Internal) => 0,
            (JobKind::Weights { mild: false }, Origin::Public) => 1,
            (JobKind::Weights { mild: true }, Origin::Internal) => 2,
            (JobKind::Weights { mild: true }, Origin::Public) => 3,
            (JobKind::TurnTable, Origin::Internal) => 4,
            (JobKind::TurnTable, Origin::Public) => 5,
        }
    }
}

struct Accepted {
    at: Instant,
    mild: bool,
    origin: Origin,
}

struct TtAccepted {
    at: Instant,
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
    /// Scalar `.w` queue, served by the scalar worker lane.
    jobs: VecDeque<Job>,
    /// The scalar `.w` job currently running.
    running: Option<Running>,
    /// Turn-table `.tt` queue, served by the dedicated `.tt` worker lane.
    tt_jobs: VecDeque<Job>,
    /// The turn-table `.tt` job currently running.
    running_tt: Option<Running>,
    /// When each scalar `.w` customization of the last hour was queued.
    accepted: VecDeque<Accepted>,
    /// When each turn-table `.tt` customization of the last hour was queued.
    tt_accepted: VecDeque<TtAccepted>,
}

impl Queue {
    fn lane_jobs(&self, lane: Lane) -> &VecDeque<Job> {
        match lane {
            Lane::Weights => &self.jobs,
            Lane::TurnTable => &self.tt_jobs,
        }
    }

    fn lane_jobs_mut(&mut self, lane: Lane) -> &mut VecDeque<Job> {
        match lane {
            Lane::Weights => &mut self.jobs,
            Lane::TurnTable => &mut self.tt_jobs,
        }
    }

    fn lane_running(&self, lane: Lane) -> Option<&Running> {
        match lane {
            Lane::Weights => self.running.as_ref(),
            Lane::TurnTable => self.running_tt.as_ref(),
        }
    }

    fn lane_running_mut(&mut self, lane: Lane) -> &mut Option<Running> {
        match lane {
            Lane::Weights => &mut self.running,
            Lane::TurnTable => &mut self.running_tt,
        }
    }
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LaneReservation {
    mem: u64,
    disk: u64,
}

/// Active per-lane RAM and disk reservations so concurrent `.w` and `.tt`
/// builds never double-count the same free memory or free disk space.
#[derive(Clone, Copy, Debug, Default)]
struct LaneReservations {
    weights: LaneReservation,
    turn_table: LaneReservation,
}

impl LaneReservations {
    fn slot_mut(&mut self, lane: Lane) -> &mut LaneReservation {
        match lane {
            Lane::Weights => &mut self.weights,
            Lane::TurnTable => &mut self.turn_table,
        }
    }

    fn other(&self, lane: Lane) -> LaneReservation {
        match lane {
            Lane::Weights => self.turn_table,
            Lane::TurnTable => self.weights,
        }
    }
}

/// RAII guard clearing `lane`'s reserved memory and disk footprint on drop
/// (normal completion, deferral, refusal, cancellation, or panic).
struct LaneReservationGuard<'a> {
    runner: &'a Runner,
    lane: Lane,
}

impl LaneReservationGuard<'_> {
    fn clear_disk(&self) {
        let mut r = self.runner.admission.lock().unwrap_or_else(PoisonError::into_inner);
        r.slot_mut(self.lane).disk = 0;
    }
}

impl Drop for LaneReservationGuard<'_> {
    fn drop(&mut self) {
        let mut r = self.runner.admission.lock().unwrap_or_else(PoisonError::into_inner);
        *r.slot_mut(self.lane) = LaneReservation::default();
    }
}

/// The server's one customizer.
pub struct Runner {
    queue: Mutex<Queue>,
    wake: Condvar,
    stop: AtomicBool,
    threads: usize,
    pool: rayon::ThreadPool,
    /// Dedicated low-priority rayon pool for `.tt` builds, lazily initialized
    /// only when at least one region enables `--customize-tt`.
    tt_pool: std::sync::OnceLock<rayon::ThreadPool>,
    /// Atomic cross-lane memory and disk admission reservations.
    admission: Mutex<LaneReservations>,
    keep_free: u64,
    per_hour: usize,
    public_hits: usize,
    public_per_hour: usize,
    public_mild_per_hour: usize,
    public_tracker: Mutex<PublicHits>,
    tt_per_hour: usize,
    tt_public_per_hour: usize,
    tt_auto_hits: usize,
    tt_public_auto_hits: usize,
    tt_internal_tracker: Mutex<PublicHits>,
    tt_public_tracker: Mutex<PublicHits>,
    lock_file: Option<PathBuf>,
    tt_lock_check_ms: AtomicU64,
    /// `Settings::after_settled`.
    after_settled: AtomicUsize,
    probe: Mutex<Probe>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Dedicated `.tt` worker thread, spawned only when at least one region has
    /// `tt_files > 0` so disabled setups spawn zero extra threads.
    tt_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Optional deterministic `free_bytes` override for disk-admission tests.
    #[cfg(test)]
    pub(crate) disk_free_override: Mutex<Option<u64>>,
    /// Called before each scalar `.w` level (tests hold a `.w` build here).
    #[cfg(test)]
    pub(crate) at_level: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Panics at the next scalar `.w` level (tests).
    #[cfg(test)]
    pub(crate) panic_next: AtomicBool,
    /// Called inside the `.tt` lane's stop check (tests hold a `.tt` build here).
    #[cfg(test)]
    pub(crate) tt_at_level: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Panics at the next `.tt` stop check (tests).
    #[cfg(test)]
    pub(crate) tt_panic_next: AtomicBool,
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
        let settings = Settings {
            threads,
            keep_free,
            per_hour,
            lock_file,
            memory_margin: margin,
            public_hits,
            public_per_hour: configured_public_per_hour,
            ..Settings::default()
        };
        Self::start_from_settings(&settings)
    }

    pub(crate) fn start_from_settings(settings: &Settings) -> Result<Arc<Runner>> {
        let threads = settings.threads.max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("customizer-{i}"))
            .start_handler(|_| lower_priority())
            .build()?;
        let public_budget = public_per_hour(settings.per_hour, settings.public_hits, settings.public_per_hour);
        let public_mild_budget = public_mild_per_hour(settings.per_hour, public_budget);
        let tt_public_budget = tt_public_per_hour(settings.tt_per_hour, settings.tt_public_per_hour);
        let lock_file_probe = settings.lock_file.clone();
        let margin = settings.memory_margin;
        let runner = Arc::new(Runner {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            threads,
            pool,
            tt_pool: std::sync::OnceLock::new(),
            admission: Mutex::new(LaneReservations::default()),
            keep_free: settings.keep_free,
            per_hour: settings.per_hour,
            public_hits: settings.public_hits,
            public_per_hour: public_budget,
            public_mild_per_hour: public_mild_budget,
            public_tracker: Mutex::new(PublicHits::default()),
            tt_per_hour: settings.tt_per_hour,
            tt_public_per_hour: tt_public_budget,
            tt_auto_hits: settings.tt_auto_hits,
            tt_public_auto_hits: settings.tt_public_auto_hits,
            tt_internal_tracker: Mutex::new(PublicHits::default()),
            tt_public_tracker: Mutex::new(PublicHits::default()),
            lock_file: settings.lock_file.clone(),
            tt_lock_check_ms: AtomicU64::new(TT_LOCK_CHECK_INTERVAL_MS),
            after_settled: AtomicUsize::new(settings.after_settled),
            probe: Mutex::new(Arc::new(move |need_bytes| {
                probe::check(lock_file_probe.as_deref(), need_bytes.saturating_add(margin))
            })),
            thread: Mutex::new(None),
            tt_thread: Mutex::new(None),
            #[cfg(test)]
            disk_free_override: Mutex::new(None),
            #[cfg(test)]
            at_level: Mutex::new(None),
            #[cfg(test)]
            panic_next: AtomicBool::new(false),
            #[cfg(test)]
            tt_at_level: Mutex::new(None),
            #[cfg(test)]
            tt_panic_next: AtomicBool::new(false),
        });
        let worker = runner.clone();
        let handle = std::thread::Builder::new()
            .name("customizer".into())
            .spawn(move || worker.work_lane(Lane::Weights))?;
        *runner.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        Ok(runner)
    }

    /// Lazily spawns the dedicated `.tt` worker lane and its low-priority rayon
    /// pool the first time a region opens with `tt_files > 0`.
    pub(crate) fn ensure_tt_worker(self: &Arc<Self>) -> Result<()> {
        let mut guard = self.tt_thread.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() || self.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if self.tt_pool.get().is_none() {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(self.threads)
                .thread_name(|i| format!("customizer-tt-{i}"))
                .start_handler(|_| lower_priority())
                .build()?;
            let _ = self.tt_pool.set(pool);
        }
        let worker = self.clone();
        let handle = std::thread::Builder::new()
            .name("customizer-tt".into())
            .spawn(move || worker.work_lane(Lane::TurnTable))?;
        *guard = Some(handle);
        Ok(())
    }

    /// Overrides the mid-build `rebuild.lock` check interval for `.tt` builds (tests).
    #[cfg(test)]
    pub(crate) fn set_tt_lock_check_interval(&self, d: Duration) {
        self.tt_lock_check_ms.store(d.as_millis() as u64, Ordering::Relaxed);
    }

    /// Whether public callers with `Capability::CUSTOMIZE` may request `.tt` builds.
    pub fn tt_public_enabled(&self) -> bool {
        self.tt_public_per_hour > 0
    }

    /// Effective hourly budget cap for `.tt` customizations.
    pub fn tt_per_hour(&self) -> usize {
        self.tt_per_hour
    }

    /// Effective hourly budget cap for public `.tt` customizations.
    pub fn tt_public_per_hour(&self) -> usize {
        self.tt_public_per_hour
    }

    /// Configured hit threshold for `.tt` auto-promotion (`0` = OFF).
    pub fn tt_auto_threshold(&self, origin: Origin) -> usize {
        match origin {
            Origin::Internal => self.tt_auto_hits,
            Origin::Public => {
                if self.tt_public_enabled() {
                    self.tt_public_auto_hits
                } else {
                    0
                }
            }
        }
    }

    fn record_tt_auto_hit(&self, origin: Origin, region: &str, key: &str) -> bool {
        let threshold = self.tt_auto_threshold(origin);
        if threshold == 0 {
            return false;
        }
        let tracker = match origin {
            Origin::Internal => &self.tt_internal_tracker,
            Origin::Public => &self.tt_public_tracker,
        };
        tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_at(region, key, Instant::now(), threshold)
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

    /// Returns the effective `(origin, mild)` of the currently running scalar
    /// job if it matches `(region, key)`, incorporating any in-flight promotion.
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

    /// Returns the effective `Origin` of the currently running `.tt` job if it
    /// matches `(region, key)`, incorporating any in-flight internal promotion.
    fn running_effective_tt(&self, region: &str, key: &str, origin: Origin) -> Origin {
        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        match &q.running_tt {
            Some(r) if r.region == region && r.key == key && r.promoted_internal => Origin::Internal,
            _ => origin,
        }
    }

    fn try_upgrade_locked(q: &mut Queue, region: &str, key: &str, profile_key: &Value, mild: bool, origin: Origin) -> Option<bool> {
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
            let cur_mild = matches!(q.jobs[pos].kind, JobKind::Weights { mild: true });
            let upgrade_origin = origin == Origin::Internal && q.jobs[pos].origin == Origin::Public;
            let upgrade_wide = !mild && cur_mild;
            if upgrade_origin || upgrade_wide {
                let mut job = q.jobs.remove(pos).unwrap();
                if upgrade_origin {
                    job.origin = Origin::Internal;
                }
                if upgrade_wide {
                    job.kind = JobKind::Weights { mild: false };
                }
                Self::insert_job(&mut q.jobs, job);
            }
            return Some(true);
        }
        None
    }

    fn try_upgrade_tt_locked(q: &mut Queue, region: &str, key: &str, profile_key: &Value, origin: Origin) -> Option<Result<TtJobState, TtRefusal>> {
        if let Some(r) = q.running_tt.as_mut()
            && r.region == region
            && r.key == key
        {
            if r.profile_key != *profile_key {
                return Some(Err(TtRefusal::HashCollision));
            }
            if origin == Origin::Internal {
                r.promoted_internal = true;
            }
            return Some(Ok(TtJobState::Building));
        }
        if let Some(pos) = q.tt_jobs.iter().position(|j| j.cache.region == region && j.key == key) {
            let queued_key = turn_table::Profile::of(q.tt_jobs[pos].cache.g, "", &q.tt_jobs[pos].params).map(|p| p.key());
            if queued_key.as_ref() != Some(profile_key) {
                return Some(Err(TtRefusal::HashCollision));
            }
            let state = if q.tt_jobs[pos].first_deferred.is_some() {
                TtJobState::Building
            } else {
                TtJobState::Queued
            };
            if origin == Origin::Internal && q.tt_jobs[pos].origin == Origin::Public {
                let mut job = q.tt_jobs.remove(pos).unwrap();
                job.origin = Origin::Internal;
                Self::insert_job(&mut q.tt_jobs, job);
            }
            return Some(Ok(state));
        }
        None
    }

    /// Atomically checks whether scalar `(region, key)` is currently running or
    /// queued under `self.queue`.
    fn try_upgrade_preparing(&self, region: &str, key: &str, profile_key: &Value, mild: bool, origin: Origin) -> Option<bool> {
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        Self::try_upgrade_locked(&mut q, region, key, profile_key, mild, origin)
    }

    /// Atomically checks whether `.tt` `(region, key)` is currently running or
    /// queued under `self.queue`, upgrading a public job to internal in place.
    fn try_upgrade_tt_preparing(&self, region: &str, key: &str, profile_key: &Value, origin: Origin) -> Option<Result<TtJobState, TtRefusal>> {
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        Self::try_upgrade_tt_locked(&mut q, region, key, profile_key, origin)
    }

    fn finish_public_refusal(&self, lane: Lane, job: Job, why: String, defer: bool) {
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(job) = self.try_requeue_promoted_internal(&mut q, lane, job, defer) {
            drop(q);
            // Record refusal under `Origin::Public` so a public refusal
            // never poisons internal cooldown tables.
            job.cache.finished_kind(job.kind, &job.key, Origin::Public, Made::Refused(Origin::Public, why));
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if self.try_requeue_promoted_internal(&mut q, lane, job, defer).is_some() {
                *q.lane_running_mut(lane) = None;
            }
        }
    }

    fn insert_job(jobs: &mut VecDeque<Job>, job: Job) {
        let prio = job.priority();
        let pos = jobs.iter().position(|j| j.priority() > prio).unwrap_or(jobs.len());
        jobs.insert(pos, job);
    }

    /// If `job` is a public job promoted to internal while running (and the
    /// runner is not stopping), re-queues it as `Origin::Internal` on its lane
    /// and returns `None`; otherwise returns `Some(job)` unchanged.
    fn try_requeue_promoted_internal(&self, q: &mut Queue, lane: Lane, mut job: Job, defer: bool) -> Option<Job> {
        if job.origin == Origin::Public && q.lane_running(lane).is_some_and(|r| r.promoted_internal) && !self.stop.load(Ordering::Relaxed) {
            if let Some(r) = q.lane_running_mut(lane).take()
                && r.promoted_wide
                && let JobKind::Weights { mild } = &mut job.kind
            {
                *mild = false;
            }
            let now = Instant::now();
            job.origin = Origin::Internal;
            job.first_deferred = None;
            job.ready = if defer { now + DEFER_FOR } else { now };
            Self::insert_job(q.lane_jobs_mut(lane), job);
            None
        } else {
            Some(job)
        }
    }

    fn dir_free_bytes(&self, dir: &Path) -> Result<u64> {
        #[cfg(test)]
        if let Some(v) = *self.disk_free_override.lock().unwrap_or_else(PoisonError::into_inner) {
            return Ok(v);
        }
        free_bytes(dir)
    }

    fn other_lane_disk(&self, lane: Lane) -> u64 {
        self.admission.lock().unwrap_or_else(PoisonError::into_inner).other(lane).disk
    }

    /// Atomically checks memory (with the other lane's active reservation) and
    /// concurrent disk headroom, then records `lane`'s reservation under an
    /// RAII guard that clears on return, deferral, cancellation, or panic.
    fn try_reserve_lane<'a>(
        &'a self,
        lane: Lane,
        own_mem: u64,
        own_disk: u64,
        dir: &Path,
        keep_free: u64,
        potential_evict_bytes: u64,
    ) -> Result<LaneReservationGuard<'a>, Made> {
        let probe = self.probe.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let mut guard = self.admission.lock().unwrap_or_else(PoisonError::into_inner);
        let other = guard.other(lane);
        if let Err(why) = probe(own_mem.saturating_add(other.mem)) {
            return Err(Made::Deferred(why));
        }
        if other.disk > 0
            && let Ok(free) = self.dir_free_bytes(dir)
        {
            let combined = own_disk.saturating_add(other.disk).saturating_add(keep_free);
            if free.saturating_add(potential_evict_bytes) < combined {
                let solo = own_disk.saturating_add(keep_free);
                if free.saturating_add(potential_evict_bytes) >= solo {
                    return Err(Made::Deferred("concurrent customization disk reserve".into()));
                }
            }
        }
        *guard.slot_mut(lane) = LaneReservation { mem: own_mem, disk: own_disk };
        drop(guard);
        Ok(LaneReservationGuard { runner: self, lane })
    }

    fn work_lane(self: Arc<Self>, lane: Lane) {
        let pool = match lane {
            Lane::Weights => &self.pool,
            Lane::TurnTable => self.tt_pool.get().expect("tt_pool initialized before tt worker spawn"),
        };
        loop {
            let job = {
                let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = Instant::now();
                    if let Some(i) = q.lane_jobs(lane).iter().position(|j| j.ready <= now) {
                        let job = q.lane_jobs_mut(lane).remove(i).unwrap();
                        let profile_key = match job.kind {
                            JobKind::Weights { .. } => weights::Profile::of(job.cache.g, "", &job.params).key(),
                            JobKind::TurnTable => turn_table::Profile::of(job.cache.g, "", &job.params).map_or(Value::Null, |p| p.key()),
                        };
                        *q.lane_running_mut(lane) = Some(Running {
                            region: job.cache.region.clone(),
                            key: job.key.clone(),
                            profile_key,
                            promoted_internal: false,
                            promoted_wide: false,
                        });
                        break job;
                    }
                    let wait = q
                        .lane_jobs(lane)
                        .iter()
                        .map(|j| j.ready.saturating_duration_since(now))
                        .min()
                        .unwrap_or(DEFER_FOR);
                    q = self.wake.wait_timeout(q, wait).unwrap_or_else(PoisonError::into_inner).0;
                }
            };
            let stop = || {
                #[cfg(test)]
                {
                    // Not held while the hook runs: a test releases it.
                    let (hook_slot, panic_flag) = match lane {
                        Lane::Weights => (&self.at_level, &self.panic_next),
                        Lane::TurnTable => (&self.tt_at_level, &self.tt_panic_next),
                    };
                    let hook = hook_slot.lock().unwrap_or_else(PoisonError::into_inner).clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                    if panic_flag.swap(false, Ordering::Relaxed) {
                        panic!("a test's panic");
                    }
                }
                self.stop.load(Ordering::Relaxed)
            };
            // A panic fails the key; it never leaves it `preparing`.
            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pool.install(|| {
                    if job.first_deferred.is_some_and(|first| first.elapsed() >= MAX_DEFER) {
                        return Made::Refused(job.origin, "deferral expired before start".into());
                    }
                    let topology = job.cache.pool.topology();
                    let (own_mem, own_disk, keep_free, potential_evict_bytes) = match job.kind {
                        JobKind::Weights { mild } => {
                            let (eff_origin, eff_mild) = self.running_effective(&job.cache.region, &job.key, job.origin, mild);
                            let evict = job.cache.room(eff_mild, eff_origin).ok().flatten().map_or(0, |(_, b)| b);
                            (estimated_w_mem_bytes(topology), estimated_w_bytes(topology), self.keep_free, evict)
                        }
                        JobKind::TurnTable => {
                            let eff_origin = self.running_effective_tt(&job.cache.region, &job.key, job.origin);
                            let evict = job.cache.room_tt(eff_origin).ok().flatten().map_or(0, |(_, b)| b);
                            (
                                estimated_tt_anon_bytes(job.cache.g, topology, job.cache.tt_frontal_bytes() as u64),
                                estimated_tt_bytes(topology).saturating_add(estimated_spill_bytes(topology)),
                                job.cache.effective_tt_keep_free(self.keep_free),
                                evict,
                            )
                        }
                    };
                    let reservation = match self.try_reserve_lane(lane, own_mem, own_disk, &job.cache.dir, keep_free, potential_evict_bytes) {
                        Ok(guard) => guard,
                        Err(made) => return made,
                    };
                    match job.kind {
                        JobKind::Weights { mild } => job.cache.make(&job.key, &job.params, mild, job.origin, self.keep_free, &stop),
                        JobKind::TurnTable => job.cache.make_tt(&job.key, &job.params, job.origin, self.keep_free, &reservation, &stop),
                    }
                })
            }))
            .unwrap_or_else(|_| {
                match job.kind {
                    JobKind::Weights { .. } => job.cache.discard(&job.key),
                    JobKind::TurnTable => job.cache.discard_tt(&job.key),
                }
                Made::Failed("panicked".into())
            });
            match made {
                Made::Deferred(why) => {
                    match job.kind {
                        JobKind::Weights { .. } => job.cache.deferred(&why),
                        JobKind::TurnTable => job.cache.tt_deferred(&why),
                    }
                    let now = Instant::now();
                    let first = job.first_deferred.unwrap_or(now);
                    if now.saturating_duration_since(first) < MAX_DEFER && !self.stop.load(Ordering::Relaxed) {
                        // Read in-flight promotion flags and clear the lane's
                        // running slot atomically under the same mutex so no
                        // promotion can be lost on re-queue.
                        let mut job = job;
                        job.first_deferred = Some(first);
                        job.ready = (now + DEFER_FOR).min(first + MAX_DEFER);
                        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(r) = q.lane_running_mut(lane).take() {
                            if r.promoted_internal {
                                job.origin = Origin::Internal;
                            }
                            if r.promoted_wide
                                && let JobKind::Weights { mild } = &mut job.kind
                            {
                                *mild = false;
                            }
                        }
                        Self::insert_job(q.lane_jobs_mut(lane), job);
                    } else if job.origin == Origin::Public {
                        self.finish_public_refusal(lane, job, format!("deferral expired: {why}"), true);
                    } else {
                        job.cache
                            .finished_kind(job.kind, &job.key, job.origin, Made::Refused(job.origin, format!("deferral expired: {why}")));
                        *self.queue.lock().unwrap_or_else(PoisonError::into_inner).lane_running_mut(lane) = None;
                    }
                }
                Made::Refused(Origin::Public, why) => {
                    // Never poison internal cooldown tables with a public-only refusal.
                    // If an internal caller promoted this running public job mid-flight,
                    // atomically re-queue it once as `Origin::Internal` instead.
                    self.finish_public_refusal(lane, job, why, false);
                }
                Made::Done { seconds, bytes, origin } => {
                    let (promoted_internal, promoted_wide) = {
                        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        q.lane_running(lane).map_or((false, false), |r| (r.promoted_internal, r.promoted_wide))
                    };
                    let final_origin = if promoted_internal { Origin::Internal } else { origin };
                    match job.kind {
                        JobKind::Weights { .. } if promoted_internal || promoted_wide => {
                            job.cache.promote_entry(&job.key, promoted_internal, promoted_wide);
                        }
                        JobKind::TurnTable if promoted_internal => {
                            job.cache.promote_tt_entry(&job.key, true);
                        }
                        _ => {}
                    }
                    job.cache.finished_kind(
                        job.kind,
                        &job.key,
                        final_origin,
                        Made::Done {
                            seconds,
                            bytes,
                            origin: final_origin,
                        },
                    );
                    // Catch any promotion that landed between `finished_kind()` and clearing the running slot.
                    let late = {
                        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        q.lane_running_mut(lane).take().map(|r| (r.promoted_internal, r.promoted_wide))
                    };
                    if let Some((pi, pw)) = late {
                        match job.kind {
                            JobKind::Weights { .. } if pi || pw => job.cache.promote_entry(&job.key, pi, pw),
                            JobKind::TurnTable if pi => job.cache.promote_tt_entry(&job.key, true),
                            _ => {}
                        }
                    }
                }
                other => {
                    let origin = match &other {
                        Made::Refused(o, _) => *o,
                        _ => job.origin,
                    };
                    job.cache.finished_kind(job.kind, &job.key, origin, other);
                    *self.queue.lock().unwrap_or_else(PoisonError::into_inner).lane_running_mut(lane) = None;
                }
            }
            self.wake.notify_all();
        }
    }

    /// Queues scalar `.w` `key` for `cache`, or why not: stopped, disabled, a
    /// full queue, or the hour's customizations all made.
    fn enqueue(&self, cache: &Arc<Cache>, key: &str, params: &Params, profile_key: &Value, mild: bool, origin: Origin) -> Result<(), &'static str> {
        if self.stop.load(Ordering::Relaxed) {
            return Err("stopping");
        }
        if origin == Origin::Public && !self.public_enabled() {
            return Err("public customization is disabled");
        }
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        match Self::try_upgrade_locked(&mut q, &cache.region, key, profile_key, mild, origin) {
            Some(true) => return Ok(()),
            Some(false) => return Err("another profile occupies this queued hash"),
            None => {}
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
                kind: JobKind::Weights { mild },
                origin,
                key: key.to_string(),
                params: params.clone(),
                ready: now,
                first_deferred: None,
            },
        );
        self.wake.notify_all();
        Ok(())
    }

    /// Queues a `.tt` turn-table build on the dedicated `.tt` worker lane under
    /// isolated `.tt` queue and hourly budgets.
    fn enqueue_tt(&self, cache: &Arc<Cache>, key: &str, params: &Params, profile_key: &Value, origin: Origin) -> Result<TtJobState, TtRefusal> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(TtRefusal::QueueFull);
        }
        if origin == Origin::Public && !self.tt_public_enabled() {
            return Err(TtRefusal::PublicDisabled);
        }
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(res) = Self::try_upgrade_tt_locked(&mut q, &cache.region, key, profile_key, origin) {
            return res;
        }
        if q.tt_jobs.len() >= TT_QUEUE {
            return Err(TtRefusal::QueueFull);
        }
        if origin == Origin::Public && q.tt_jobs.iter().filter(|j| j.origin == Origin::Public).count() >= TT_PUBLIC_QUEUE {
            return Err(TtRefusal::QueueFull);
        }
        let hour = Duration::from_secs(3600);
        while q.tt_accepted.front().is_some_and(|a| a.at.elapsed() >= hour) {
            q.tt_accepted.pop_front();
        }
        if q.tt_accepted.len() >= self.tt_per_hour {
            return Err(TtRefusal::HourlyLimit);
        }
        if origin == Origin::Public && q.tt_accepted.iter().filter(|a| a.origin == Origin::Public).count() >= self.tt_public_per_hour {
            return Err(TtRefusal::PublicLimit);
        }
        let now = Instant::now();
        q.tt_accepted.push_back(TtAccepted { at: now, origin });
        Self::insert_job(
            &mut q.tt_jobs,
            Job {
                cache: cache.clone(),
                kind: JobKind::TurnTable,
                origin,
                key: key.to_string(),
                params: params.clone(),
                ready: now,
                first_deferred: None,
            },
        );
        self.wake.notify_all();
        Ok(TtJobState::Queued)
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

    /// Whether scalar `.w` `key` is queued or being made for `region`.
    pub fn preparing(&self, region: &str, key: &str) -> bool {
        Self::holds(&self.queue.lock().unwrap_or_else(PoisonError::into_inner), region, key)
    }

    /// Scalar `.w` keys queued or being made for `region`.
    pub fn preparing_count(&self, region: &str) -> usize {
        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        q.jobs.iter().filter(|j| j.cache.region == region).count() + usize::from(q.running.as_ref().is_some_and(|r| r.region == region))
    }

    /// Turn-table `.tt` keys queued or being made for `region`.
    pub fn tt_preparing_count(&self, region: &str) -> usize {
        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        q.tt_jobs.iter().filter(|j| j.cache.region == region).count() + usize::from(q.running_tt.as_ref().is_some_and(|r| r.region == region))
    }

    /// `(queued_count, is_building_now)` for `.tt` jobs on `region` (for `/v1/health`).
    pub fn tt_queued_and_building(&self, region: &str) -> (usize, bool) {
        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let queued = q.tt_jobs.iter().filter(|j| j.cache.region == region).count();
        let building = q.running_tt.as_ref().is_some_and(|r| r.region == region);
        (queued, building)
    }

    /// Whether `.tt` `(region, hash, profile_key)` is queued or actively building.
    pub fn tt_job_state(&self, region: &str, hash: &str, profile_key: &Value) -> Option<TtJobState> {
        let q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if q.running_tt
            .as_ref()
            .is_some_and(|r| r.region == region && r.key == hash && r.profile_key == *profile_key)
        {
            return Some(TtJobState::Building);
        }
        q.tt_jobs
            .iter()
            .find(|j| j.cache.region == region && j.key == hash && turn_table::Profile::of(j.cache.g, "", &j.params).is_some_and(|p| p.key() == *profile_key))
            .map(|j| {
                if j.first_deferred.is_some() {
                    TtJobState::Building
                } else {
                    TtJobState::Queued
                }
            })
    }

    /// Stops: both queues are dropped, and any running `.w` or `.tt` build
    /// stops at its next cooperative check, its partial files deleted. Waits
    /// up to `wait` for both worker lanes.
    pub fn shutdown(&self, wait: Duration) {
        self.stop.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + wait;
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        q.jobs.clear();
        q.tt_jobs.clear();
        self.wake.notify_all();
        while q.running.is_some() || q.running_tt.is_some() {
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
        if let Some(h) = self.tt_thread.lock().unwrap_or_else(PoisonError::into_inner).take() {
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

struct TtEntry {
    pooled: Arc<PooledTurnTable>,
    used: u64,
    last: Option<Instant>,
    bytes: u64,
    origin: Origin,
}

#[derive(Default)]
struct TtEntries {
    list: Vec<TtEntry>,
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
    // Separate turn-table `.tt` telemetry & cooldown tables so `.tt` refusals
    // never poison scalar `.w` requests.
    tt_made: u64,
    tt_public_made: u64,
    tt_deferred: u64,
    tt_last_deferred: Option<String>,
    tt_refused: u64,
    tt_public_refused: u64,
    tt_failed: u64,
    /// `(at, wait, failed)` for internal `.tt` refusals and all `.tt` failures.
    tt_tried: HashMap<String, (Instant, Duration, bool)>,
    /// Bounded (`MAX_PUBLIC_TRACKED`) public `.tt` refusal cooldown table.
    tt_public_tried: HashMap<String, (Instant, Duration, u64)>,
    tt_public_tried_tick: u64,
}

/// One region's cache of customized profiles (scalar `.w` and optional `.tt`).
pub struct Cache {
    region: String,
    dir: PathBuf,
    files: usize,
    tt_files: usize,
    tt_keep_free: Option<u64>,
    tt_frontal_mb: usize,
    g: &'static Graph,
    pool: Arc<Pool>,
    runner: Arc<Runner>,
    entries: Mutex<Entries>,
    tt_entries: Mutex<TtEntries>,
    /// Lock-free count of cached dynamic `.tt` entries so `touch_tt` and
    /// `has_tt_profile` skip the mutex when empty.
    tt_count: AtomicUsize,
    generation: AtomicU64,
    status: Mutex<Status>,
    /// The map's custom metrics (`Map::custom`): emptied when a file comes
    /// or goes, so none keeps an evicted file mapped (its disk held).
    custom: Arc<Mutex<crate::profiles::Lru>>,
    /// `IN_USE`, in milliseconds (tests shorten it).
    in_use_ms: AtomicU64,
    /// `TT_IN_USE`, in milliseconds (tests shorten it).
    tt_in_use_ms: AtomicU64,
}

/// A cached scalar weights file's name: its key and `.w`.
fn file_name(key: &str) -> String {
    format!("{key}.w")
}

/// A cached turn-table file's name: its key and `.tt`.
fn tt_file_name(key: &str) -> String {
    format!("{key}.tt")
}

/// A staged turn-table file's name while building: `<key>.tt.building`.
fn tt_building_name(key: &str) -> String {
    format!("{key}.tt.building")
}

fn is_key(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_partial_w(name: &str) -> bool {
    if let Some(k) = name.strip_suffix(".w.partial") {
        return is_key(k);
    }
    if let Some((k, rest)) = name.split_once(".w.partial.") {
        return is_key(k) && !rest.is_empty();
    }
    false
}

fn is_temp_tt(name: &str) -> bool {
    let Some((k, rest)) = name.split_once(".tt.") else {
        return false;
    };
    if !is_key(k) {
        return false;
    }
    rest == "building" || rest == "partial" || rest.starts_with("partial.") || rest == "building.partial" || rest.starts_with("building.partial.")
}

fn is_spill_dir(name: &str) -> bool {
    name.starts_with("spill-") || name.starts_with(".sw-tt-spill-")
}

static TT_SPILL_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII temporary spill directory created strictly inside `<build_dir>`
/// (never `/tmp`), removed automatically on return, cancellation, or panic.
struct SpillDirGuard {
    path: PathBuf,
}

impl SpillDirGuard {
    fn create_in(parent: &Path, key: &str) -> Result<Self> {
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TT_SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("spill-{key}-{pid}-{seq}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self { path: dir }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating spill directory {}", dir.display())),
            }
        }
        anyhow::bail!("could not allocate unique spill directory in {}", parent.display())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// RAII guard for `<build_dir>/<key>.tt.building`, ensuring uncommitted or
/// panicked builds leave zero `.tt.building` or `.tt.building.partial*` files.
struct BuildingFileGuard {
    dir: PathBuf,
    key: String,
    path: PathBuf,
    disarmed: bool,
}

impl BuildingFileGuard {
    fn new(dir: &Path, key: &str) -> Self {
        let path = dir.join(tt_building_name(key));
        let _ = std::fs::remove_file(&path);
        Self {
            dir: dir.to_path_buf(),
            key: key.to_string(),
            path,
            disarmed: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for BuildingFileGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = std::fs::remove_file(&self.path);
            remove_files_with_prefix(&self.dir, &format!("{}.tt.building.partial", self.key));
        }
    }
}

fn remove_files_with_prefix(dir: &Path, prefix: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(prefix) && e.path().is_file() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A build directory's name, as `Cache::open` makes them:
/// `<built_at>-<hierarchy id>-<version>` (or older directories
/// without the version).
fn is_build(name: &str) -> bool {
    let mut parts = name.splitn(3, '-');
    let (Some(at), Some(id)) = (parts.next(), parts.next()) else {
        return false;
    };
    let version = parts.next().unwrap_or("0");
    !at.is_empty() && at.bytes().all(|b| b.is_ascii_digit()) && is_key(id) && !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// Reads the `"origin"` tag from a customized `.w` or `.tt` file's metadata section.
/// Files without an origin tag (including those written by earlier versions)
/// load as `Origin::Internal`.
fn read_origin(path: &Path, magic: &[u8; 8]) -> Origin {
    read_origin_any(path, &[magic])
}

fn read_origin_any(path: &Path, magics: &[&[u8; 8]]) -> Origin {
    let Ok((secs, _)) = sidewinder_core::sections::MappedSections::open_any(path, magics) else {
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

/// Canonical `(key_hash, key)` for a turn-table CCH profile, if eligible.
pub(crate) fn tt_profile_hash_and_key(g: &Graph, p: &Params) -> Option<(String, Value)> {
    let prof = turn_table::Profile::of(g, "", p)?;
    Some((prof.key_hash(), prof.key()))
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
        Self::open_with_tt(region, root, files, TtCacheConfig::default(), g, pool, runner, custom)
    }

    /// Like [`Cache::open`], additionally enabling on-demand turn-table `.tt`
    /// caching according to `tt`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_tt(
        region: &str,
        root: &Path,
        files: usize,
        tt: TtCacheConfig,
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
        let tt_files = if pool.has_down() { tt.files.min(MAX_TT_FILES) } else { 0 };
        let tt_frontal_mb = tt.frontal_mb.clamp(MIN_TT_FRONTAL_MB, MAX_TT_FRONTAL_MB);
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
        let mut found_tt: Vec<(std::time::SystemTime, Arc<PooledTurnTable>, u64, Origin)> = Vec::new();
        for e in std::fs::read_dir(&dir)?.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if is_spill_dir(&name) {
                    std::fs::remove_dir_all(&p).with_context(|| format!("removing {}", p.display()))?;
                    removed.push(p.display().to_string());
                }
                continue;
            }
            if let Some(k) = name.strip_suffix(".w").filter(|k| is_key(k)) {
                let loaded = pool.weights(&p, g).and_then(|w| {
                    anyhow::ensure!(w.key_hash == k, "customized for {}, not {k}", w.key_hash);
                    Ok(w)
                });
                match loaded {
                    Ok(w) => {
                        let meta = e.metadata()?;
                        let origin = read_origin(&p, weights::MAGIC);
                        found.push((meta.modified()?, Arc::new(w), meta.len(), origin));
                    }
                    Err(why) => {
                        std::fs::remove_file(&p)?;
                        removed.push(format!("{}: {why:#}", p.display()));
                    }
                }
            } else if let Some(k) = name.strip_suffix(".tt").filter(|k| is_key(k)) {
                if tt_files == 0 {
                    std::fs::remove_file(&p)?;
                    removed.push(format!("{}: over 0 turn-table files", p.display()));
                    continue;
                }
                let loaded = pool.load_turn_table(&p, g).and_then(|t| {
                    anyhow::ensure!(t.key_hash == k, "customized for {}, not {k}", t.key_hash);
                    Ok(t)
                });
                match loaded {
                    Ok(t) => {
                        let meta = e.metadata()?;
                        let origin = read_origin_any(&p, &[turn_table::MAGIC, turn_table::MAGIC_V2]);
                        found_tt.push((meta.modified()?, Arc::new(t), meta.len(), origin));
                    }
                    Err(why) => {
                        std::fs::remove_file(&p)?;
                        removed.push(format!("{}: {why:#}", p.display()));
                    }
                }
            } else if (is_partial_w(&name) || is_temp_tt(&name)) && p.is_file() {
                // Sweep our own unfinished staged writes (`*.w.partial*`, `*.tt.partial*`, `*.tt.building*`).
                std::fs::remove_file(&p)?;
                removed.push(p.display().to_string());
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

        // Keep internal `.tt` files ahead of public `.tt` files when trimming to `tt_files`.
        found_tt.sort_by_key(|f| (f.3 == Origin::Public, std::cmp::Reverse(f.0)));
        for (_, t, _, _) in found_tt.drain(tt_files.min(found_tt.len())..) {
            let path = t.path.clone();
            drop(t);
            std::fs::remove_file(&path)?;
            removed.push(format!("{}: over {tt_files} turn-table files", path.display()));
        }
        found_tt.sort_by_key(|f| f.0);
        let mut tt_entries = TtEntries::default();
        for (_, pooled, bytes, origin) in found_tt {
            tt_entries.tick += 1;
            pool.insert_turn_table(pooled.clone());
            tt_entries.list.push(TtEntry {
                pooled,
                used: tt_entries.tick,
                last: None,
                bytes,
                origin,
            });
        }
        if tt_files > 0 {
            runner.ensure_tt_worker()?;
        }
        let initial_tt_count = tt_entries.list.len();
        let cache = Arc::new(Cache {
            region: region.to_string(),
            dir,
            files,
            tt_files,
            tt_keep_free: tt.keep_free,
            tt_frontal_mb,
            g,
            pool,
            runner,
            entries: Mutex::new(entries),
            tt_entries: Mutex::new(tt_entries),
            tt_count: AtomicUsize::new(initial_tt_count),
            generation: AtomicU64::new(0),
            status: Mutex::new(Status::default()),
            custom,
            in_use_ms: AtomicU64::new(IN_USE.as_millis() as u64),
            tt_in_use_ms: AtomicU64::new(TT_IN_USE.as_millis() as u64),
        });
        Ok((cache, removed))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn files(&self) -> usize {
        self.files
    }

    pub fn tt_files(&self) -> usize {
        self.tt_files
    }

    pub fn tt_frontal_mb(&self) -> usize {
        self.tt_frontal_mb
    }

    pub fn tt_frontal_bytes(&self) -> usize {
        self.tt_frontal_mb << 20
    }

    /// Effective minimum free disk floor for `.tt` builds: optional
    /// `--customize-tt-keep-free-gb` can only tighten (never loosen) the global
    /// `--customize-keep-free-gb` floor.
    fn effective_tt_keep_free(&self, default_keep_free: u64) -> u64 {
        self.tt_keep_free.map_or(default_keep_free, |v| v.max(default_keep_free))
    }

    /// Shortens scalar `IN_USE` (tests).
    #[cfg(test)]
    pub(crate) fn set_in_use(&self, d: Duration) {
        self.in_use_ms.store(d.as_millis() as u64, Ordering::Relaxed);
    }

    /// Shortens turn-table `TT_IN_USE` (tests).
    #[cfg(test)]
    pub(crate) fn set_tt_in_use(&self, d: Duration) {
        self.tt_in_use_ms.store(d.as_millis() as u64, Ordering::Relaxed);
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

    /// A cached profile was searched under, as its own estimate, a blend
    /// endpoint (`Mix2` or vertex-level), or another's bound: every referenced
    /// cached profile is evicted last, and not within `IN_USE`.
    pub fn touch(&self, potentials: &Arc<sidewinder_core::hierarchy::customize::Potentials>) {
        let mut e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let tick = e.tick + 1;
        let now = Instant::now();
        let mut touched = false;
        for x in &mut e.list {
            if potentials.references(&x.pooled.potentials) {
                x.used = tick;
                x.last = Some(now);
                touched = true;
            }
        }
        if touched {
            e.tick = tick;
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
            remove_files_with_prefix(&self.dir, &format!("{}.partial", file_name(key)));
            let _ = std::fs::remove_file(path);
        }
    }

    /// Deletes what a `.tt` customization that panicked may have left of `key`.
    fn discard_tt(&self, key: &str) {
        let _ = std::fs::remove_file(self.dir.join(tt_building_name(key)));
        remove_files_with_prefix(&self.dir, &format!("{}.tt.building.partial", key));
        remove_files_with_prefix(&self.dir, &format!("{}.tt.partial", key));
        if !self.has_tt(key) {
            let _ = std::fs::remove_file(self.dir.join(tt_file_name(key)));
        }
    }

    /// Number of dynamic `.tt` files currently cached for this region.
    pub fn tt_len(&self) -> usize {
        self.tt_count.load(Ordering::Acquire)
    }

    /// Number of `.tt` jobs currently queued or building for this region.
    pub fn tt_preparing_count(&self) -> usize {
        self.runner.tt_preparing_count(&self.region)
    }

    /// Whether `.tt` auto-promotion on route/matrix hits is enabled for `origin`.
    pub fn tt_auto_enabled(&self, origin: Origin) -> bool {
        self.tt_files > 0 && self.runner.tt_auto_threshold(origin) > 0 && (origin == Origin::Internal || self.runner.tt_public_enabled())
    }

    /// Cached dynamic `.tt` handles (diagnostics & tests).
    #[cfg(test)]
    pub(crate) fn tt_profiles(&self) -> Vec<Arc<PooledTurnTable>> {
        self.tt_entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .map(|e| e.pooled.clone())
            .collect()
    }

    /// The origin recorded for cached `.tt` hash `key`, if loaded.
    #[cfg(test)]
    pub(crate) fn tt_origin_of(&self, key: &str) -> Option<Origin> {
        self.tt_entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .find(|e| e.pooled.key_hash == key)
            .map(|e| e.origin)
    }

    fn tt_stats(&self) -> (usize, usize, u64) {
        let e = self.tt_entries.lock().unwrap_or_else(PoisonError::into_inner);
        let cached = e.list.len();
        let public_cached = e.list.iter().filter(|x| x.origin == Origin::Public).count();
        let bytes: u64 = e.list.iter().map(|x| x.bytes).sum();
        (cached, public_cached, bytes)
    }

    fn promote_tt_entry(&self, key: &str, to_internal: bool) {
        if !to_internal {
            return;
        }
        let mut e = self.tt_entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(x) = e.list.iter_mut().find(|x| x.pooled.key_hash == key) {
            x.origin = Origin::Internal;
        }
    }

    pub fn has_tt(&self, key: &str) -> bool {
        if self.tt_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.tt_entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .any(|e| e.pooled.key_hash == key)
    }

    pub fn has_tt_profile(&self, p: &Params) -> bool {
        if self.tt_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        let Some((hash, key)) = tt_profile_hash_and_key(self.g, p) else {
            return false;
        };
        self.has_tt_profile_key(&hash, &key)
    }

    fn has_tt_profile_key(&self, hash: &str, key: &Value) -> bool {
        if self.tt_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.tt_entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .iter()
            .any(|e| e.pooled.key_hash == hash && e.pooled.key == *key)
    }

    /// Marks a cached dynamic `.tt` as recently used on a `Map::custom` hit or
    /// miss so hot custom `.tt`s stay protected within `TT_IN_USE` and are
    /// evicted last. Lock-free no-op when no dynamic `.tt` is cached.
    pub fn touch_tt(&self, tt: &Arc<TurnTable>) {
        if self.tt_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut e = self.tt_entries.lock().unwrap_or_else(PoisonError::into_inner);
        e.tick += 1;
        let tick = e.tick;
        if let Some(x) = e.list.iter_mut().find(|x| Arc::ptr_eq(&x.pooled.table, tt)) {
            x.used = tick;
            x.last = Some(Instant::now());
        }
    }

    fn can_evict_tt(entry: &TtEntry, origin: Origin) -> bool {
        match origin {
            Origin::Public => entry.origin == Origin::Public,
            Origin::Internal => true,
        }
    }

    fn room_tt(&self, origin: Origin) -> Result<Option<(String, u64)>, (TtRefusal, String)> {
        let e = self.tt_entries.lock().unwrap_or_else(PoisonError::into_inner);
        if e.list.len() < self.tt_files {
            return Ok(None);
        }
        let eligible: Vec<&TtEntry> = e.list.iter().filter(|x| Self::can_evict_tt(x, origin)).collect();
        if eligible.is_empty() {
            return match origin {
                Origin::Public => Err((
                    TtRefusal::CacheFull,
                    format!("all {} turn-tables are internal profiles', kept from a public one", self.tt_files),
                )),
                Origin::Internal => Err((TtRefusal::CacheFull, "turn-table cache holds 0 files".into())),
            };
        }
        let in_use = Duration::from_millis(self.tt_in_use_ms.load(Ordering::Relaxed));
        let Some(x) = eligible
            .into_iter()
            .filter(|x| x.last.is_none_or(|t| t.elapsed() >= in_use))
            .min_by_key(|x| (x.origin == Origin::Internal, x.used))
        else {
            return Err((TtRefusal::InUse, format!("all eligible turn-tables used in the last {} s", in_use.as_secs())));
        };
        Ok(Some((x.pooled.key_hash.clone(), x.bytes)))
    }

    fn is_tt_tried(&self, key: &str, origin: Origin) -> Option<TtRefusal> {
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        s.tt_tried.retain(|_, (at, wait, _)| at.elapsed() < *wait);
        if let Some(&(_, _, failed)) = s.tt_tried.get(key) {
            return Some(if failed { TtRefusal::FailedCooldown } else { TtRefusal::Cooldown });
        }
        if origin == Origin::Public {
            s.tt_public_tried.retain(|_, (at, wait, _)| at.elapsed() < *wait);
            if s.tt_public_tried.contains_key(key) {
                return Some(TtRefusal::Cooldown);
            }
        }
        None
    }

    fn refuse_tt(&self, key: &str, origin: Origin, wait: Duration, failed: bool) {
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if failed {
            s.tt_failed += 1;
            s.tt_tried.insert(key.to_string(), (now, wait, true));
            return;
        }
        s.tt_refused += 1;
        match origin {
            Origin::Internal => {
                s.tt_tried.insert(key.to_string(), (now, wait, false));
            }
            Origin::Public => {
                s.tt_public_refused += 1;
                s.tt_public_tried_tick += 1;
                let tick = s.tt_public_tried_tick;
                if !s.tt_public_tried.contains_key(key) && s.tt_public_tried.len() >= MAX_PUBLIC_TRACKED {
                    s.tt_public_tried.retain(|_, (at, w, _)| at.elapsed() < *w);
                    if s.tt_public_tried.len() >= MAX_PUBLIC_TRACKED
                        && let Some(oldest) = s.tt_public_tried.iter().min_by_key(|(_, (_, _, u))| *u).map(|(k, _)| k.clone())
                    {
                        s.tt_public_tried.remove(&oldest);
                    }
                }
                s.tt_public_tried.insert(key.to_string(), (now, wait, tick));
            }
        }
    }

    /// Read-only status of `p`'s `.tt` on this cache without enqueuing or
    /// mutating LRU state.
    pub fn peek_tt_status(&self, p: &Params) -> Option<TtRequestOutcome> {
        if self.pool.has_static_turn_table(self.g, p) || self.has_tt_profile(p) {
            return Some(TtRequestOutcome::Ready);
        }
        let (hash, profile_key) = tt_profile_hash_and_key(self.g, p)?;
        match self.runner.tt_job_state(&self.region, &hash, &profile_key) {
            Some(TtJobState::Building) => Some(TtRequestOutcome::Building),
            Some(TtJobState::Queued) => Some(TtRequestOutcome::Queued),
            None => None,
        }
    }

    /// Requests an on-demand `.tt` sidecar for eligible custom profile `p`.
    pub fn request_tt_with_origin(self: &Arc<Self>, p: &Params, origin: Origin) -> TtRequestOutcome {
        if self.tt_files == 0 {
            return TtRequestOutcome::Disabled(if !self.pool.has_down() {
                TtDisabledReason::NoDownTopology
            } else {
                TtDisabledReason::CustomTtDisabled
            });
        }
        if origin == Origin::Public && !self.runner.tt_public_enabled() {
            return if self.pool.has_static_turn_table(self.g, p) || self.has_tt_profile(p) {
                TtRequestOutcome::Ready
            } else {
                TtRequestOutcome::Refused(TtRefusal::PublicDisabled)
            };
        }
        let Some((key, profile_key)) = tt_profile_hash_and_key(self.g, p) else {
            return TtRequestOutcome::Refused(TtRefusal::NotCustom);
        };
        if self.pool.has_static_turn_table(self.g, p) {
            return TtRequestOutcome::Ready;
        }
        if self.has_tt_profile_key(&key, &profile_key) {
            if origin == Origin::Internal {
                self.promote_tt_entry(&key, true);
            }
            return TtRequestOutcome::Ready;
        }
        if self.has_tt(&key) {
            return TtRequestOutcome::Refused(TtRefusal::HashCollision);
        }
        if let Some(res) = self.runner.try_upgrade_tt_preparing(&self.region, &key, &profile_key, origin) {
            return match res {
                Ok(TtJobState::Building) => TtRequestOutcome::Building,
                Ok(TtJobState::Queued) => TtRequestOutcome::Queued,
                Err(r) => TtRequestOutcome::Refused(r),
            };
        }
        // Re-check cache in case the running job published right before queue lock.
        if self.has_tt_profile_key(&key, &profile_key) {
            if origin == Origin::Internal {
                self.promote_tt_entry(&key, true);
            }
            return TtRequestOutcome::Ready;
        }
        if self.has_tt(&key) {
            return TtRequestOutcome::Refused(TtRefusal::HashCollision);
        }
        if let Some(refusal) = self.is_tt_tried(&key, origin) {
            return TtRequestOutcome::Refused(refusal);
        }
        let evict = match self.room_tt(origin) {
            Ok(v) => v,
            Err((refusal, why)) => {
                eprintln!("customizer {}: refused {key}.tt: ({}) {why}", self.region, origin.as_str());
                self.refuse_tt(&key, origin, RETRY_AFTER, false);
                return TtRequestOutcome::Refused(refusal);
            }
        };
        // Non-evicting up-front disk headroom check so doomed builds don't consume queue or hourly slots.
        let topology = self.pool.topology();
        let keep_free = self.effective_tt_keep_free(self.runner.keep_free);
        let required = estimated_tt_bytes(topology)
            .saturating_add(estimated_spill_bytes(topology))
            .saturating_add(keep_free);
        let potential_free = evict.as_ref().map_or(0, |(_, bytes)| *bytes);
        if let Ok(free) = self.runner.dir_free_bytes(&self.dir)
            && free.saturating_add(potential_free) < required
        {
            eprintln!(
                "customizer {}: refused {key}.tt: ({}) not enough disk after turn-table customization and reserve",
                self.region,
                origin.as_str()
            );
            self.refuse_tt(&key, origin, RETRY_AFTER, false);
            return TtRequestOutcome::Refused(TtRefusal::DiskFull);
        }
        match self.runner.enqueue_tt(self, &key, p, &profile_key, origin) {
            Ok(TtJobState::Queued) => TtRequestOutcome::Queued,
            Ok(TtJobState::Building) => TtRequestOutcome::Building,
            Err(refusal) => {
                eprintln!("customizer {}: refused {key}.tt: ({}) {}", self.region, origin.as_str(), refusal.code());
                self.refuse_tt(&key, origin, RETRY_AFTER, false);
                TtRequestOutcome::Refused(refusal)
            }
        }
    }

    /// Opt-in automatic `.tt` promotion on route/matrix hits (`tt_auto_hits` /
    /// `tt_public_auto_hits`); strictly a no-op when thresholds are `0` (default).
    pub fn record_tt_auto_hit(self: &Arc<Self>, p: &Params, origin: Origin) -> bool {
        if !self.tt_auto_enabled(origin) || turn_table::check_eligible(p).is_err() {
            return false;
        }
        let Some((key, profile_key)) = tt_profile_hash_and_key(self.g, p) else {
            return false;
        };
        if self.pool.has_static_turn_table(self.g, p) || self.has_tt_profile_key(&key, &profile_key) {
            return true;
        }
        if self.has_tt(&key) {
            return false;
        }
        if let Some(res) = self.runner.try_upgrade_tt_preparing(&self.region, &key, &profile_key, origin) {
            return res.is_ok();
        }
        if self.has_tt_profile_key(&key, &profile_key) {
            return true;
        }
        if self.has_tt(&key) || self.is_tt_tried(&key, origin).is_some() {
            return false;
        }
        if !self.runner.record_tt_auto_hit(origin, &self.region, &key) {
            return false;
        }
        matches!(
            self.request_tt_with_origin(p, origin),
            TtRequestOutcome::Ready | TtRequestOutcome::Building | TtRequestOutcome::Queued
        )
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
        if self.files == 0 {
            return false;
        }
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
        if self.files == 0 || !self.public_enabled() {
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

    fn ensure_disk_and_room(&self, origin: Origin, mild: bool, solo_required: u64, other_disk: u64, only_evict_if_tight: bool) -> Result<(), Made> {
        let evict = self.room(mild, origin).map_err(|why| Made::Refused(origin, why))?;
        let free = self.runner.dir_free_bytes(&self.dir).map_err(|e| Made::Failed(format!("{e:#}")))?;
        let potential_free = evict.as_ref().map_or(0, |e| e.1);
        let required = solo_required.saturating_add(other_disk);
        if free.saturating_add(potential_free) < solo_required {
            return Err(Made::Refused(origin, "not enough disk after customization and reserve".into()));
        }
        if free.saturating_add(potential_free) < required {
            return Err(Made::Deferred("concurrent customization disk reserve".into()));
        }
        if (!only_evict_if_tight || free < required)
            && let Some((old, _)) = evict
        {
            self.evict(&old, origin, mild).map_err(|why| Made::Refused(origin, why))?;
            // Only the filesystem knows whether the unlinked mapping freed disk.
            match self.runner.dir_free_bytes(&self.dir) {
                Ok(free) if free >= required => {}
                Ok(free) if free >= solo_required => return Err(Made::Deferred("concurrent customization disk reserve".into())),
                Ok(_) => return Err(Made::Refused(origin, "not enough disk actually freed after eviction".into())),
                Err(e) => return Err(Made::Failed(format!("{e:#}"))),
            }
        }
        Ok(())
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
        let need = estimated_w_bytes(&topology);
        let required = need.saturating_add(keep_free);
        let other_disk = self.runner.other_lane_disk(Lane::Weights);
        // Room and disk check first so a doomed build doesn't burn CPU. Only
        // pre-evict before customization when disk space actually requires
        // reclaiming the victim up front; otherwise keep warm files intact
        // until customization completes and is ready to write.
        if let Err(made) = self.ensure_disk_and_room(origin, mild, required, other_disk, true) {
            return made;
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
        let other_disk = self.runner.other_lane_disk(Lane::Weights);
        if let Err(made) = self.ensure_disk_and_room(origin, mild, required, other_disk, false) {
            return made;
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

    fn ensure_tt_disk_and_room(&self, origin: Origin, solo_required: u64, other_disk: u64, only_evict_if_tight: bool) -> Result<(), Made> {
        let evict = self.room_tt(origin).map_err(|(_, why)| Made::Refused(origin, why))?;
        let free = self.runner.dir_free_bytes(&self.dir).map_err(|e| Made::Failed(format!("{e:#}")))?;
        let potential_free = evict.as_ref().map_or(0, |e| e.1);
        let required = solo_required.saturating_add(other_disk);
        if free.saturating_add(potential_free) < solo_required {
            return Err(Made::Refused(origin, "not enough disk after turn-table customization and reserve".into()));
        }
        if free.saturating_add(potential_free) < required {
            return Err(Made::Deferred("concurrent customization disk reserve".into()));
        }
        if (!only_evict_if_tight || free < required)
            && let Some((old, _)) = evict
        {
            self.evict_tt(&old, origin).map_err(|why| Made::Refused(origin, why))?;
            match self.runner.dir_free_bytes(&self.dir) {
                Ok(free) if free >= required => {}
                Ok(free) if free >= solo_required => return Err(Made::Deferred("concurrent customization disk reserve".into())),
                Ok(_) => return Err(Made::Refused(origin, "not enough disk actually freed after turn-table eviction".into())),
                Err(e) => return Err(Made::Failed(format!("{e:#}"))),
            }
        }
        Ok(())
    }

    /// Builds `key`'s `.tt` sidecar via Stage (b)'s streaming multifrontal
    /// engine (on the runner's low-priority pool) and hot-attaches it to `Pool`.
    fn make_tt(
        &self,
        key: &str,
        params: &Params,
        origin: Origin,
        default_keep_free: u64,
        reservation: &LaneReservationGuard<'_>,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Made {
        let origin = self.runner.running_effective_tt(&self.region, key, origin);
        if self.tt_files == 0 {
            return Made::Refused(origin, "turn-table customization is disabled".into());
        }
        if turn_table::check_eligible(params).is_err() {
            return Made::Refused(origin, "profile is ineligible for turn-table customization".into());
        }
        let Some(profile) = turn_table::Profile::of(self.g, "custom", params) else {
            return Made::Refused(origin, "profile is ineligible for turn-table customization".into());
        };
        if profile.key_hash() != key {
            return Made::Failed(format!("key {} for {key}", profile.key_hash()));
        }
        let profile_key = profile.key();
        if self.pool.has_static_turn_table(self.g, params) || self.has_tt_profile_key(key, &profile_key) {
            return Made::Nothing;
        }
        if self.has_tt(key) {
            return Made::Refused(origin, "a different profile occupies this hash".into());
        }
        if !self.pool.has_down() {
            return Made::Failed("turn-table customization requires downward topology in .hier (rebuild without --no-down)".into());
        }
        let started = Instant::now();
        let topology = self.pool.topology().clone();
        let keep_free = self.effective_tt_keep_free(default_keep_free);
        let required_build = estimated_tt_bytes(&topology)
            .saturating_add(estimated_spill_bytes(&topology))
            .saturating_add(keep_free);
        let other_disk = self.runner.other_lane_disk(Lane::TurnTable);
        // Up-front disk & room admission: only pre-evict if disk is actually tight;
        // otherwise keep warm `.tt` files serving during the build.
        if let Err(made) = self.ensure_tt_disk_and_room(origin, required_build, other_disk, true) {
            return made;
        }
        // Populate & borrow `Pool::order` off HTTP threads to save 4*n bytes.
        let existing_order = match self.pool.ensure_order() {
            Ok(order) => order,
            Err(e) => return Made::Failed(format!("invalid hierarchy rank permutation: {e:#}")),
        };
        let spill_dir = match SpillDirGuard::create_in(&self.dir, key) {
            Ok(d) => d,
            Err(e) => return Made::Failed(format!("{e:#}")),
        };
        let mut building = BuildingFileGuard::new(&self.dir, key);

        // Mid-build cooperative yield if an external `rebuild.lock` is acquired.
        let lock_yielded = AtomicBool::new(false);
        let last_lock_check_ms = AtomicU64::new(0);
        let lock_check_interval_ms = self.runner.tt_lock_check_ms.load(Ordering::Relaxed);
        let lock_file = self.runner.lock_file.as_deref();
        let tt_stop = || -> bool {
            if stop() {
                return true;
            }
            if let Some(lf) = lock_file {
                let should_check = if lock_check_interval_ms == 0 {
                    true
                } else {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let prev = last_lock_check_ms.load(Ordering::Relaxed);
                    elapsed_ms.saturating_sub(prev) >= lock_check_interval_ms
                        && last_lock_check_ms
                            .compare_exchange(prev, elapsed_ms, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                };
                if should_check && probe::check_lock(Some(lf)).is_err() {
                    lock_yielded.store(true, Ordering::Release);
                    return true;
                }
            }
            false
        };

        let meta_origin = self.runner.running_effective_tt(&self.region, key, origin);
        let meta = json!({
            "threads": rayon::current_num_threads(),
            "version": env!("CARGO_PKG_VERSION"),
            "by": "server",
            "origin": meta_origin.as_str(),
        });
        let finalize_meta = |m: &mut Value| {
            let effective = self.runner.running_effective_tt(&self.region, key, origin);
            m["origin"] = json!(effective.as_str());
        };
        let opts = turn_table::StreamOptions {
            frontal_budget_bytes: self.tt_frontal_bytes(),
            spill_parent: Some(spill_dir.path()),
            existing_order: Some(existing_order),
            perfect_prune: true,
            format: turn_table::TtFormat::V1,
            finalize_meta: Some(&finalize_meta),
        };
        let written = turn_table::customize_to_file_with_options(building.path(), self.g, &topology, &self.pool.id, &profile, &opts, &meta, &tt_stop);
        // Immediately release spill directory and clear `.tt`'s disk reservation
        // before commit-time checks (`building.path()` is already accounted for
        // in `free_bytes`, and renaming it into place adds zero bytes).
        drop(spill_dir);
        reservation.clear_disk();

        let report = match written {
            Ok(Some(r)) => r,
            Ok(None) => {
                if lock_yielded.load(Ordering::Acquire) && !self.runner.stop.load(Ordering::Relaxed) {
                    return Made::Deferred("rebuild lock acquired mid-build".into());
                }
                return Made::Nothing;
            }
            Err(e) => return Made::Failed(format!("writing {}: {e:#}", building.path().display())),
        };
        if stop() {
            return Made::Nothing;
        }
        if lock_yielded.load(Ordering::Acquire) && !self.runner.stop.load(Ordering::Relaxed) {
            return Made::Deferred("rebuild lock acquired mid-build".into());
        }

        // Commit-time eviction: only evict a warm `.tt` after Stage (b) succeeded.
        let origin = self.runner.running_effective_tt(&self.region, key, origin);
        if let Err(made) = self.ensure_tt_disk_and_room(origin, keep_free, 0, false) {
            return made;
        }

        let final_path = self.dir.join(tt_file_name(key));
        if let Err(e) = std::fs::rename(building.path(), &final_path) {
            return Made::Failed(format!("publishing {}: {e}", final_path.display()));
        }
        building.disarm();

        if stop() {
            let _ = std::fs::remove_file(&final_path);
            return Made::Nothing;
        }

        let pooled = match self.pool.load_turn_table(&final_path, self.g) {
            Ok(t) if t.key_hash == key && t.key == profile_key => Arc::new(t),
            Ok(t) => {
                drop(t);
                let _ = std::fs::remove_file(&final_path);
                return Made::Failed(format!("read back as {}", key));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&final_path);
                return Made::Failed(format!("reading {} back: {e:#}", final_path.display()));
            }
        };

        // Atomic hot-attach & cache coherence protocol:
        // 1. Record in `tt_entries` + bump `tt_count`
        // 2. Insert into `Pool::dynamic_turn_tables`
        // 3. Invalidate `Map::custom` via `changed()` so stale `Metric`s without `.tt` are dropped!
        {
            let mut e = self.tt_entries.lock().unwrap_or_else(PoisonError::into_inner);
            e.tick += 1;
            let used = e.tick;
            e.list.push(TtEntry {
                pooled: pooled.clone(),
                used,
                last: Some(Instant::now()),
                bytes: report.file_bytes,
                origin,
            });
            self.tt_count.store(e.list.len(), Ordering::Release);
        }
        self.pool.insert_turn_table(pooled);
        self.changed();
        Made::Done {
            seconds: started.elapsed().as_secs_f64(),
            bytes: report.file_bytes,
            origin,
        }
    }

    /// Two-phase safe eviction for dynamic `.tt` files:
    /// 1. Detach from `Pool::dynamic_turn_tables` first so no new request can pin it.
    /// 2. Drain `Map::custom` LRU outside locks.
    /// 3. Verify `can_evict_tt`, `TT_IN_USE`, `Arc::strong_count == 1`, and `!is_mapping_shared()`.
    ///    On any in-flight holder, roll back cleanly into `Pool`.
    /// 4. Unlink and unmap outside all locks so disk space is reclaimed immediately.
    fn evict_tt(&self, key: &str, origin: Origin) -> Result<(), String> {
        let Some(detached) = self.pool.remove_turn_table(key) else {
            return Err("eviction candidate disappeared".into());
        };
        drop(detached);
        self.clear_metrics();

        let outcome: Result<TtEntry, (Arc<PooledTurnTable>, String)> = {
            let mut e = self.tt_entries.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(i) = e.list.iter().position(|x| x.pooled.key_hash == key) else {
                return Err("eviction candidate disappeared".into());
            };
            let x = &e.list[i];
            if !Self::can_evict_tt(x, origin) {
                Err((x.pooled.clone(), "eviction candidate is protected from this customization".into()))
            } else {
                let in_use = Duration::from_millis(self.tt_in_use_ms.load(Ordering::Relaxed));
                if x.last.is_some_and(|t| t.elapsed() < in_use)
                    || Arc::strong_count(&x.pooled) > 1
                    || Arc::strong_count(&x.pooled.table) > 1
                    || x.pooled.table.is_mapping_shared()
                {
                    Err((x.pooled.clone(), "eviction candidate recently used or still held by a search".into()))
                } else {
                    let gone = e.list.remove(i);
                    self.tt_count.store(e.list.len(), Ordering::Release);
                    Ok(gone)
                }
            }
        };
        let gone = match outcome {
            Ok(gone) => gone,
            Err((restored, why)) => {
                self.pool.insert_turn_table(restored);
                self.changed();
                return Err(why);
            }
        };
        match std::fs::remove_file(&gone.pooled.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                let restored = gone.pooled.clone();
                {
                    let mut e = self.tt_entries.lock().unwrap_or_else(PoisonError::into_inner);
                    e.list.push(gone);
                    self.tt_count.store(e.list.len(), Ordering::Release);
                }
                self.pool.insert_turn_table(restored);
                self.changed();
                return Err(format!("unlink: {err}"));
            }
        }
        drop(gone);
        self.changed();
        eprintln!("customizer {}: evicted {key}.tt", self.region);
        Ok(())
    }

    /// A file came or went: custom metrics are made again, under what the
    /// cache now holds.
    fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.clear_metrics();
    }

    fn clear_metrics(&self) {
        let retired = self.custom.lock().unwrap_or_else(PoisonError::into_inner).take();
        // Runs only on customizer worker lanes; no shared mutex is held during munmap.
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
        match std::fs::remove_file(&gone.pooled.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                // No new cache entry can be inserted by another worker. Keep
                // the file tracked if unlink failed; it reclaimed no disk.
                self.entries.lock().unwrap_or_else(PoisonError::into_inner).list.push(gone);
                return Err(format!("unlink: {e}"));
            }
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

    fn tt_deferred(&self, why: &str) {
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        s.tt_deferred += 1;
        s.tt_last_deferred = Some(why.to_string());
        eprintln!("customizer {}: deferred turn-table: {why}", self.region);
    }

    fn finished_kind(&self, kind: JobKind, key: &str, origin: Origin, made: Made) {
        match kind {
            JobKind::Weights { .. } => self.finished(key, origin, made),
            JobKind::TurnTable => self.finished_tt(key, origin, made),
        }
    }

    /// Records and logs how a scalar `.w` customization ended.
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

    /// Records and logs how a `.tt` customization ended.
    fn finished_tt(&self, key: &str, origin: Origin, made: Made) {
        match made {
            Made::Done {
                seconds,
                bytes,
                origin: done_origin,
            } => {
                let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
                s.tt_made += 1;
                if done_origin == Origin::Public {
                    s.tt_public_made += 1;
                }
                drop(s);
                eprintln!(
                    "customizer {}: made {key}.tt ({}) in {seconds:.1} s ({:.1} MB); {} of {} turn-tables",
                    self.region,
                    done_origin.as_str(),
                    bytes as f64 / 1e6,
                    self.tt_len(),
                    self.tt_files
                );
            }
            Made::Nothing => {}
            Made::Deferred(why) => self.tt_deferred(&why),
            Made::Refused(refused_origin, why) => {
                self.refuse_tt(key, refused_origin, RETRY_AFTER, false);
                eprintln!("customizer {}: refused {key}.tt: ({}) {why}", self.region, refused_origin.as_str());
            }
            Made::Failed(why) => {
                self.refuse_tt(key, origin, RETRY_FAILED, true);
                eprintln!("customizer {}: failed {key}.tt: ({}) {why}", self.region, origin.as_str());
            }
        }
    }

    /// What health says of the region's cache.
    pub fn health(&self) -> Value {
        let s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = json!({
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
        });
        if self.tt_files > 0 {
            let (queued, building) = self.runner.tt_queued_and_building(&self.region);
            let (cached, public_cached, bytes) = self.tt_stats();
            out["turnTables"] = json!({
                "files": self.tt_files,
                "cached": cached,
                "publicCached": public_cached,
                "queued": queued,
                "building": building,
                "bytes": bytes,
                "frontalBudgetMb": self.tt_frontal_mb,
                "made": s.tt_made,
                "publicMade": s.tt_public_made,
                "deferred": s.tt_deferred,
                "lastDeferred": s.tt_last_deferred,
                "refused": s.tt_refused,
                "publicRefused": s.tt_public_refused,
                "failed": s.tt_failed,
            });
        }
        out
    }
}

use anyhow::Context;

impl App {
    /// Custom profiles' own weights (and optional `.tt` turn-tables), made on
    /// demand in the regions `settings` turns on. A region without a hierarchy,
    /// or whose cache can't be opened, serves without it, and the log says why.
    /// With no region on, nothing changes.
    pub fn with_customizer(mut self, settings: &customizer::Settings) -> Result<App> {
        if !settings.any() {
            return Ok(self);
        }
        let runner = customizer::Runner::start_from_settings(settings)?;
        let mut on = false;
        for map in &mut self.maps {
            let files = settings.files.get(&map.region).copied().unwrap_or(0).min(customizer::MAX_FILES);
            let mut tt_files = settings.tt_files.get(&map.region).copied().unwrap_or(0).min(customizer::MAX_TT_FILES);
            if files == 0 && tt_files == 0 {
                continue;
            }
            let Some(pool) = map.hierarchy.clone() else {
                eprintln!("customizer {}: off: no hierarchy", map.region);
                continue;
            };
            if tt_files > 0 && !pool.has_down() {
                eprintln!("customizer {}: turn-tables off: hierarchy has no downward topology (--no-down)", map.region);
                map.tt_no_down = true;
                tt_files = 0;
                if files == 0 {
                    continue;
                }
            }
            let tt_cfg = customizer::TtCacheConfig {
                files: tt_files,
                keep_free: settings.tt_keep_free,
                frontal_mb: settings.tt_frontal_mb,
            };
            match customizer::Cache::open_with_tt(&map.region, &settings.dir, files, tt_cfg, map.g, pool, runner.clone(), map.custom.clone()) {
                Ok((cache, removed)) => {
                    for r in removed {
                        eprintln!("customizer {}: removed {r}", map.region);
                    }
                    let public_note = if runner.public_enabled() {
                        format!("; public on (hits {}, {}/hr)", runner.public_hits(), runner.public_per_hour())
                    } else {
                        String::new()
                    };
                    let tt_note = if cache.tt_files() > 0 {
                        format!("; turn-tables {} of {} ({} MiB front)", cache.tt_len(), cache.tt_files(), cache.tt_frontal_mb())
                    } else {
                        String::new()
                    };
                    eprintln!(
                        "customizer {}: on, {} of {files} files cached in {}; {} threads, {:.1} GB kept free{public_note}{tt_note}",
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
mod tt_tests;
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
            job.first_deferred = Some(Instant::now() - MAX_DEFER);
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
                kind: JobKind::Weights { mild: true },
                origin: Origin::Public,
                key: hash.clone(),
                params: p.clone(),
                ready: now,
                first_deferred: Some(deadline - MAX_DEFER),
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
            assert_eq!(job.kind, JobKind::Weights { mild: false });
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

    #[test]
    fn custom_mix2_blend_touches_and_protects_both_cached_endpoints() {
        let dir = std::env::temp_dir().join(format!("sidewinder-mix2-touch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = town();
        let pool = write_pool(g, &dir.join("map"), &["safer", "direct"]);
        let runner = Runner::start(1, 0, usize::MAX).unwrap();
        let custom_lru: Arc<Mutex<profiles::Lru>> = Default::default();
        let (cache, _) = Cache::open("mix2-touch", &dir.join("cache"), 2, g, pool.clone(), runner, custom_lru.clone()).unwrap();
        cache.set_in_use(IN_USE);

        let mut map = Map::new(g).with_region("mix2-touch").with_hierarchy(Some(pool));
        map.cache = Some(cache.clone());
        map.custom = custom_lru;

        // Build two cached custom endpoints differing only in distance_influence.
        let p_lo = Params {
            custom: true,
            busy_factor: 0.25,
            distance_influence: 200.0,
            ..Params::builtin("safer", None).unwrap()
        };
        let p_hi = Params {
            distance_influence: 800.0,
            ..p_lo.clone()
        };
        let p_mid = Params {
            distance_influence: 400.0,
            ..p_lo.clone()
        };
        let h_lo = Profile::of(g, "", &p_lo).key_hash();
        let h_hi = Profile::of(g, "", &p_hi).key_hash();
        assert!(cache.request(&h_lo, &p_lo));
        assert!(cache.request(&h_hi, &p_hi));
        wait_for(|| !cache.preparing(&h_lo) && !cache.preparing(&h_hi));
        assert!(cache.has_profile(&h_lo, &p_lo));
        assert!(cache.has_profile(&h_hi, &p_hi));

        // Capture weak handles to both underlying mmaps.
        let handles = cache.profiles();
        assert_eq!(handles.len(), 2);
        let weak_maps: Vec<_> = handles.iter().map(|p| Arc::downgrade(p.potentials.mapping().unwrap())).collect();
        drop(handles);

        // Query the intermediate custom profile: must select Mix2 and report "shared".
        assert_eq!(map.peek_estimate_of(&p_mid), "shared");
        assert_eq!(map.estimate_of(&p_mid), "shared");
        let m_mid = map.custom_metric(&p_mid);
        let est = m_mid.potential.as_ref().expect("Mix2 estimate");
        assert!(est.potentials.is_mix2(), "custom blend must use Mix2");
        assert!(est.blend.is_none());
        assert_eq!(est.divide, 1.0);
        assert_eq!(est.looseness(), 1.0);

        // Both cached endpoints must have been touched by `touch_cached_handles` and
        // protected from eviction within `IN_USE`, even after dropping our local `m_mid`.
        let mix_pot = est.potentials.clone();
        drop(m_mid);
        assert!(
            cache.evict(&h_lo, Origin::Internal, false).is_err(),
            "lower Mix2 endpoint must be protected by IN_USE touch"
        );
        assert!(
            cache.evict(&h_hi, Origin::Internal, false).is_err(),
            "upper Mix2 endpoint must be protected by IN_USE touch"
        );

        // With IN_USE expired, holding the Mix2 `Potentials` directly must still
        // protect BOTH endpoints via `is_mapping_shared()`.
        cache.set_in_use(Duration::ZERO);
        assert!(
            cache.evict(&h_lo, Origin::Internal, false).is_err(),
            "live Mix2 handle must protect lower endpoint via is_mapping_shared"
        );
        assert!(
            cache.evict(&h_hi, Origin::Internal, false).is_err(),
            "live Mix2 handle must protect upper endpoint via is_mapping_shared"
        );

        // Dropping the Mix2 handle releases both mmaps so both endpoints evict cleanly.
        drop(mix_pot);
        assert!(cache.evict(&h_lo, Origin::Internal, false).is_ok());
        assert!(cache.evict(&h_hi, Origin::Internal, false).is_ok());
        for w in weak_maps {
            assert!(w.upgrade().is_none(), "evicted endpoint mapping must be released");
        }

        cache.runner.shutdown(Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
