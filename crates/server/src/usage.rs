//! Aggregate counts only. Never receive request bodies or credentials here.
use crate::admission::QueueKind;
use crate::clients::{Identity, OverMonthly, Plan, atomic_write};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Default daily cap on distinct managed-key identities tracked per UTC day.
/// Configurable per meter via `Meter::set_max_tracked_daily_ids` or
/// `Meter::with_max_tracked_daily_ids`.
pub const DEFAULT_MAX_TRACKED_DAILY_IDS: usize = 40_000;

type ManagedPredicate = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub fn now() -> u64 {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(unix) = CLOCK.with(|c| c.get()) {
        return unix;
    }
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// A fixed `now()` for a test on this thread (a current-thread runtime
    /// serves its requests here too), so it never depends on the real date.
    pub static CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}
/// Proleptic Gregorian `(year, month, day)` from days since 1970-01-01
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (y + i64::from(m <= 2), m, d)
}
pub fn day(seconds: u64) -> String {
    let (y, m, d) = civil_from_days((seconds / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}
pub fn today() -> String {
    day(now())
}
/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}
/// Seconds from `unix` to 00:00 UTC on the 1st of the next month: a monthly
/// refusal's `Retry-After`.
pub(crate) fn to_next_month(unix: u64) -> u64 {
    let (y, m, _) = civil_from_days((unix / 86_400) as i64);
    let (y, m) = if m == 12 { (y + 1, 1) } else { (y, i64::from(m) + 1) };
    (days_from_civil(y, m, 1) as u64 * 86400).saturating_sub(unix)
}
/// The month's days before `day` (all of them through it with `through`).
fn month_days(day: &str, through: bool) -> Vec<String> {
    (1..=31)
        .map(|d| format!("{}-{d:02}", &day[..7]))
        .filter(|d| valid_day(d) && (d.as_str() < day || (through && d == day)))
        .collect()
}
fn same_month(a: &str, b: &str) -> bool {
    a.get(..7) == b.get(..7)
}
/// A client's admitted requests on a day: what the daily and monthly limits count.
fn admitted(endpoints: &BTreeMap<String, Counts>) -> u64 {
    endpoints.values().map(|c| c.admitted).fold(0, u64::saturating_add)
}
/// Adds the days' admitted totals per client into `totals`. A day that can't
/// be read is left out (with `strict`, an error).
fn add_days(dir: &Path, days: &[String], totals: &mut HashMap<String, u64>, strict: bool) -> Result<()> {
    for d in days {
        match Daily::read(dir, d) {
            Ok(daily) => {
                for (id, endpoints) in &daily.clients {
                    let n = admitted(endpoints);
                    if n > 0 {
                        let total = totals.entry(id.clone()).or_default();
                        *total = total.saturating_add(n);
                    }
                }
            }
            Err(e) if strict => return Err(e.context(format!("usage day {d}"))),
            Err(_) => eprintln!("Cannot read a usage day for the month's count; leaving it out."),
        }
    }
    Ok(())
}
/// The month's admitted requests per client, from its day files through
/// `day` (`sidewinder usage`). Exact, whatever the month file says.
pub fn month_totals(dir: &Path, day: &str) -> Result<BTreeMap<String, u64>> {
    ensure!(valid_day(day), "Invalid usage day; use YYYY-MM-DD");
    let mut totals = HashMap::new();
    add_days(dir, &month_days(day, true), &mut totals, true)?;
    Ok(totals.into_iter().collect())
}
/// A day file as the month file saw it: replaced (every write is a rename,
/// so a new inode), grown or touched, and it no longer matches.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Stamp {
    len: u64,
    ino: u64,
    mtime: i64,
    mtime_ns: i64,
}
impl Stamp {
    fn of(path: &Path) -> std::io::Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(path) {
            Ok(m) => Ok(Some(Self {
                len: m.size(),
                ino: m.ino(),
                mtime: m.mtime(),
                mtime_ns: m.mtime_nsec(),
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    /// The month's day files before `before`, as they are now.
    fn days(dir: &Path, before: &str) -> std::io::Result<BTreeMap<String, Self>> {
        let mut out = BTreeMap::new();
        for d in month_days(before, false) {
            if let Some(stamp) = Self::of(&dir.join(format!("{d}.json")))? {
                out.insert(d, stamp);
            }
        }
        Ok(out)
    }
}
/// `usage/<yyyy-mm>.month.json`: the month's closed days, per client, saved
/// when a day closes so a restart needn't read the month's day files. A cache
/// of them, trusted only while every day file it covers is exactly as it was
/// written beside it, and no other exists; otherwise rebuilt from them.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MonthFile {
    version: u32,
    month: String,
    /// The totals are the month's days before this one.
    before: String,
    /// The day files the totals came from, as they were.
    days: BTreeMap<String, Stamp>,
    /// Admitted requests per client.
    clients: BTreeMap<String, u64>,
}
impl MonthFile {
    fn path(dir: &Path, month: &str) -> PathBuf {
        dir.join(format!("{month}.month.json"))
    }
    /// The month file for `today`'s month, if it still holds: the month's
    /// day files before today are the ones it saw, unchanged.
    fn read(dir: &Path, today: &str) -> Option<Self> {
        let file: Self = serde_json::from_slice(&std::fs::read(Self::path(dir, &today[..7])).ok()?).ok()?;
        let fits = file.version == 1 && file.month == today[..7] && valid_day(&file.before) && same_month(&file.before, today) && file.before.as_str() <= today;
        let covered = file.days.keys().all(|d| *d < file.before);
        (fits && covered && Stamp::days(dir, today).ok()? == file.days).then_some(file)
    }
    /// The month's closed days before `today`, and whether the file needs
    /// writing (rebuilt, or it ends before today).
    fn load(dir: &Path, today: &str) -> (HashMap<String, u64>, bool) {
        if let Some(file) = Self::read(dir, today) {
            return (file.clients.into_iter().collect(), file.before != today);
        }
        let days = month_days(today, false);
        let mut closed = HashMap::new();
        if !days.is_empty() {
            eprintln!("Usage month file missing or out of date; adding up the month's day files.");
            let _ = add_days(dir, &days, &mut closed, false);
        }
        (closed, true)
    }
    /// Writes the month to `before` with the day files as they are now: call
    /// it after writing them.
    fn write(dir: &Path, before: &str, clients: BTreeMap<String, u64>) -> Result<()> {
        let file = Self {
            version: 1,
            month: before[..7].into(),
            before: before.into(),
            days: Stamp::days(dir, before)?,
            clients,
        };
        atomic_write(&Self::path(dir, &file.month), &serde_json::to_vec_pretty(&file)?, 0o644, false)
    }
}
pub fn valid_day(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' || b.iter().enumerate().any(|(i, b)| i != 4 && i != 7 && !b.is_ascii_digit()) {
        return false;
    }
    let y: u32 = s[..4].parse().unwrap();
    let m: usize = s[5..7].parse().unwrap();
    let d: u32 = s[8..].parse().unwrap();
    let leap = y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    y >= 1970 && (1..=12).contains(&m) && d >= 1 && d <= [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][m - 1]
}
#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub requests: u64,
    #[serde(default)]
    pub admitted: u64,
    pub answers: BTreeMap<String, u64>,
    pub legs: u64,
    pub settled: u64,
    pub engine_ms: u64,
    pub rejections: BTreeMap<String, u64>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Daily {
    pub version: u32,
    pub day: String,
    pub clients: BTreeMap<String, BTreeMap<String, Counts>>,
}
impl Daily {
    fn empty(day: String) -> Self {
        Self {
            version: 1,
            day,
            clients: BTreeMap::new(),
        }
    }
    pub fn read(dir: &Path, day: &str) -> Result<Self> {
        ensure!(valid_day(day), "Invalid usage day; use YYYY-MM-DD");
        match std::fs::read(dir.join(format!("{day}.json"))) {
            Ok(bytes) => {
                let result: Self = serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid usage file"))?;
                ensure!(result.version == 1 && result.day == day, "Usage file version or day mismatch");
                Ok(result)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::empty(day.into())),
            Err(e) => Err(e).context("Cannot read usage file"),
        }
    }
    pub fn summary(&self) -> String {
        let mut out =
            String::from("CLIENT\tREQUESTS\t200\t4XX\t5XX\tLEGS\tSETTLED\tENGINE_MS\tRATE_LIMITED\tBUSY\tAUTH\tMONTHLY_LIMIT\tNOT_IN_PLAN\tPLAN_LIMIT\n");
        for (client, endpoints) in &self.clients {
            let mut totals = [0u64; 13];
            for c in endpoints.values() {
                let numbers = [
                    c.requests,
                    *c.answers.get("200").unwrap_or(&0),
                    c.answers
                        .iter()
                        .filter(|(k, _)| k.starts_with("4xx:"))
                        .map(|(_, n)| *n)
                        .fold(0, u64::saturating_add),
                    *c.answers.get("5xx").unwrap_or(&0),
                    c.legs,
                    c.settled,
                    c.engine_ms,
                    *c.rejections.get("rate_limited").unwrap_or(&0),
                    *c.rejections.get("busy").unwrap_or(&0),
                    *c.rejections.get("auth").unwrap_or(&0),
                    *c.rejections.get("monthly_limit").unwrap_or(&0),
                    *c.rejections.get("not_in_plan").unwrap_or(&0),
                    *c.rejections.get("plan_limit").unwrap_or(&0),
                ];
                for (total, n) in totals.iter_mut().zip(numbers) {
                    *total = total.saturating_add(n);
                }
            }
            out.push_str(&format!("{client}\t{}\n", totals.map(|n| n.to_string()).join("\t")));
        }
        out
    }
}
struct Bucket {
    tokens: f64,
    updated: Instant,
    rate: Option<u32>,
    burst: Option<u32>,
    active: Arc<AtomicU32>,
}
impl Bucket {
    fn new(plan: &Plan, at: Instant) -> Self {
        Self {
            tokens: f64::from(plan.burst.unwrap_or(0)),
            updated: at,
            rate: plan.requests_per_second,
            burst: plan.burst,
            active: Arc::new(AtomicU32::new(0)),
        }
    }
}
/// The month the monthly limit counts: closed days' admitted totals per
/// client, beside `current`'s in `days`.
#[derive(Default)]
struct Month {
    /// The newest UTC day begun or flushed; `closed` is its month's days before it.
    current: String,
    closed: HashMap<String, u64>,
    /// Changed since the month file was written.
    dirty: bool,
}
struct State {
    managed: bool,
    retained_ids: Option<HashSet<String>>,
    dirty: HashSet<String>,
    days: BTreeMap<String, Daily>,
    month: Month,
    buckets: HashMap<String, Bucket>,
    /// Search endpoints' own buckets, at the same plans' numbers: interactive
    /// searches don't spend a key's routing rate. The daily count is shared.
    search_buckets: HashMap<String, Bucket>,
}
impl State {
    fn buckets_for(&mut self, search: bool) -> &mut HashMap<String, Bucket> {
        if search { &mut self.search_buckets } else { &mut self.buckets }
    }
    /// One admitted request more or less on `day`: a closed day of the month
    /// (a request begun before midnight, refunded after) moves its total too.
    fn admitted_changed(&mut self, day: &str, client: &str, more: bool) {
        self.admitted_changed_by(day, client, 1, more);
    }
    /// `delta` admitted requests more or less on `day`: a closed day of the
    /// month moves its total by `delta` too.
    fn admitted_changed_by(&mut self, day: &str, client: &str, delta: u64, more: bool) {
        if delta == 0 {
            return;
        }
        let m = &mut self.month;
        if day < m.current.as_str() && same_month(day, &m.current) {
            let n = m.closed.entry(client.into()).or_default();
            *n = if more { n.saturating_add(delta) } else { n.saturating_sub(delta) };
            m.dirty = true;
        }
    }
}
/// The endpoint a response says it answered, when its body decided it: usage
/// counts the request under this label instead of its route path (`Ticket::relabel`).
#[derive(Clone, Copy, Debug)]
pub struct Label(pub &'static str);
pub struct Meter {
    flushing: Mutex<()>,
    migrating: Mutex<()>,
    active: Arc<AtomicU64>,
    dir: Option<PathBuf>,
    max_tracked_daily_ids: AtomicUsize,
    managed_predicate: RwLock<Option<ManagedPredicate>>,
    known_managed: Mutex<HashMap<String, String>>,
    state: Mutex<State>,
    managed: Mutex<State>,
    /// Requests whose month was looked up: only plans with a monthly rule.
    #[cfg(test)]
    pub(crate) month_lookups: AtomicU64,
}
struct TicketState {
    endpoint: String,
    legs: u64,
    settled: u64,
    engine_ms: u64,
}
impl TicketState {
    fn new(endpoint: &str) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            endpoint: endpoint.into(),
            legs: 0,
            settled: 0,
            engine_ms: 0,
        }))
    }
}
#[derive(Clone)]
pub struct Ticket {
    meter: Arc<Meter>,
    day: String,
    client: String,
    shared: Arc<Mutex<TicketState>>,
    admitted: bool,
    rate_charge: Option<(u32, u32)>,
    daily_requests: Option<u64>,
    monthly_refuse_cap: Option<u64>,
    unix: u64,
    tracked: bool,
    managed: bool,
    /// A search endpoint's: its bucket is the key's search bucket.
    search: bool,
}
struct ExtraQuotaReservation {
    meter: Arc<Meter>,
    day: String,
    client: String,
    endpoint: String,
    managed: bool,
    extra: u64,
}
/// Guard holding extra daily/monthly quota units reserved for a multi-item
/// request. Call [`Self::commit`] once the work succeeds; dropping the guard
/// without committing refunds the reserved `admitted` and `requests` counts.
#[must_use = "dropping ExtraQuotaGuard without commit() immediately refunds the reserved quota"]
pub struct ExtraQuotaGuard {
    reservation: Option<ExtraQuotaReservation>,
}
impl ExtraQuotaGuard {
    /// A no-op guard holding zero reserved extra quota.
    pub fn noop() -> Self {
        Self { reservation: None }
    }
    /// Commits the reserved extra quota so dropping this guard will not refund it.
    pub fn commit(mut self) {
        self.reservation = None;
    }
}
impl std::fmt::Debug for ExtraQuotaGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtraQuotaGuard")
            .field("extra", &self.reservation.as_ref().map_or(0, |r| r.extra))
            .finish()
    }
}
impl Drop for ExtraQuotaGuard {
    fn drop(&mut self) {
        let Some(res) = self.reservation.take() else {
            return;
        };
        if res.extra == 0 {
            return;
        }
        let mut state = res.meter.lock_with_day(res.managed, &res.day);
        state.dirty.insert(res.day.clone());
        if let Some(c) = state
            .days
            .get_mut(&res.day)
            .and_then(|d| d.clients.get_mut(&res.client))
            .and_then(|eps| eps.get_mut(&res.endpoint))
        {
            c.admitted = c.admitted.saturating_sub(res.extra);
            c.requests = c.requests.saturating_sub(res.extra);
        }
        state.admitted_changed_by(&res.day, &res.client, res.extra, false);
    }
}
pub struct Lease {
    active: Arc<AtomicU32>,
    total: Arc<AtomicU64>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
        self.total.fetch_sub(1, Ordering::Relaxed);
    }
}
pub struct Limited {
    pub seconds: u64,
    /// True when the refusal came from a shared-pool cap rather than the key's
    /// own rate/daily/monthly/concurrency limit; refunds the key's rate token
    /// and daily count.
    pub pool_busy: bool,
    /// The error's code: `rate_limited`, or `monthly_limit`.
    pub code: &'static str,
    pub message: &'static str,
}
enum MigrateTarget<'a> {
    Single(&'a str),
    Predicate(&'a ManagedPredicate),
}

impl Meter {
    pub fn open(dir: Option<PathBuf>) -> Result<Arc<Self>> {
        Self::open_at(dir, now())
    }
    #[doc(hidden)]
    pub fn open_at(dir: Option<PathBuf>, unix: u64) -> Result<Arc<Self>> {
        if let Some(dir) = &dir {
            // Read recovery and periodic flush report failures without blocking startup.
            let _ = std::fs::create_dir_all(dir);
        }
        let today = day(unix);
        let daily = if let Some(dir) = &dir {
            Self::read_day(dir, &today)
        } else {
            Daily::empty(today.clone())
        };
        let (closed, dirty) = dir.as_ref().map_or_else(Default::default, |dir| MonthFile::load(dir, &today));
        let ordinary_month = Month {
            current: today.clone(),
            closed,
            dirty,
        };
        let managed_month = Month {
            current: today.clone(),
            closed: HashMap::new(),
            dirty,
        };
        Ok(Arc::new(Self {
            flushing: Mutex::new(()),
            migrating: Mutex::new(()),
            active: Arc::new(AtomicU64::new(0)),
            dir,
            max_tracked_daily_ids: AtomicUsize::new(DEFAULT_MAX_TRACKED_DAILY_IDS),
            managed_predicate: RwLock::new(None),
            known_managed: Mutex::new(HashMap::new()),
            state: Mutex::new(State {
                managed: false,
                retained_ids: None,
                dirty: HashSet::new(),
                days: BTreeMap::from([(today.clone(), daily)]),
                month: ordinary_month,
                buckets: HashMap::new(),
                search_buckets: HashMap::new(),
            }),
            managed: Mutex::new(State {
                managed: true,
                retained_ids: None,
                dirty: HashSet::new(),
                days: BTreeMap::from([(today.clone(), Daily::empty(today))]),
                month: managed_month,
                buckets: HashMap::new(),
                search_buckets: HashMap::new(),
            }),
            #[cfg(test)]
            month_lookups: AtomicU64::new(0),
        }))
    }
    /// Sets the maximum number of distinct managed-key identities tracked per UTC day.
    pub fn set_max_tracked_daily_ids(&self, max: usize) {
        self.max_tracked_daily_ids.store(max, Ordering::Relaxed);
    }
    /// Builder variant of `set_max_tracked_daily_ids`.
    pub fn with_max_tracked_daily_ids(self: Arc<Self>, max: usize) -> Arc<Self> {
        self.set_max_tracked_daily_ids(max);
        self
    }
    /// The maximum number of distinct managed-key identities tracked per UTC day.
    pub fn max_tracked_daily_ids(&self) -> usize {
        self.max_tracked_daily_ids.load(Ordering::Relaxed)
    }
    fn migrate_primary_to_managed(&self, target: MigrateTarget<'_>) {
        let (moved_days, moved_closed) = {
            let mut primary = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let mut days = Vec::new();
            let mut closed = Vec::new();
            match target {
                MigrateTarget::Single(id) => {
                    for (d, daily) in &mut primary.days {
                        if let Some(endpoints) = daily.clients.remove(id) {
                            days.push((d.clone(), BTreeMap::from([(id.to_string(), endpoints)])));
                        }
                    }
                    if let Some(n) = primary.month.closed.remove(id) {
                        closed.push((id.to_string(), n));
                    }
                }
                MigrateTarget::Predicate(pred) => {
                    for (d, daily) in &mut primary.days {
                        let mut extracted = BTreeMap::new();
                        daily.clients.retain(|id, counts| {
                            if pred(id) {
                                extracted.insert(id.clone(), counts.clone());
                                false
                            } else {
                                true
                            }
                        });
                        if !extracted.is_empty() {
                            days.push((d.clone(), extracted));
                        }
                    }
                    primary.month.closed.retain(|id, n| {
                        if pred(id) {
                            closed.push((id.clone(), *n));
                            false
                        } else {
                            true
                        }
                    });
                }
            }
            (days, closed)
        };
        if !moved_days.is_empty() || !moved_closed.is_empty() {
            let mut managed = self.managed.lock().unwrap_or_else(PoisonError::into_inner);
            for (d, extracted) in moved_days {
                let target = managed.days.entry(d.clone()).or_insert_with(|| Daily::empty(d));
                for (id, counts) in extracted {
                    merge_endpoints(target.clients.entry(id).or_default(), counts);
                }
            }
            for (id, n) in moved_closed {
                let total = managed.month.closed.entry(id).or_default();
                *total = total.saturating_add(n);
            }
        }
    }

    fn insert_known_managed(&self, known: &mut HashMap<String, String>, id: &str, day: &str) {
        let cap = self.max_tracked_daily_ids();
        Self::evict_known_managed(known, cap.saturating_sub(1), day);
        if cap > 0 {
            known.insert(id.to_string(), day.to_string());
        }
    }

    /// Installs a classifier identifying persisted client IDs that belong to the
    /// managed-key shard on startup and day-file reloads, and migrates any
    /// already-loaded matching entries from the primary shard to the managed shard.
    pub fn set_managed_predicate(&self, predicate: impl Fn(&str) -> bool + Send + Sync + 'static) {
        let pred: ManagedPredicate = Arc::new(predicate);
        *self.managed_predicate.write().unwrap_or_else(PoisonError::into_inner) = Some(pred.clone());
        self.migrate_primary_to_managed(MigrateTarget::Predicate(&pred));
    }
    /// Builder variant of `set_managed_predicate`.
    pub fn with_managed_predicate(self: Arc<Self>, predicate: impl Fn(&str) -> bool + Send + Sync + 'static) -> Arc<Self> {
        self.set_managed_predicate(predicate);
        self
    }
    fn belongs_to_managed(&self, id: &str) -> bool {
        if let Some(pred) = self.managed_predicate.read().unwrap_or_else(PoisonError::into_inner).as_ref() {
            return pred(id);
        }
        self.known_managed.lock().unwrap_or_else(PoisonError::into_inner).contains_key(id)
    }
    fn evict_known_managed(known: &mut HashMap<String, String>, max_len: usize, current_day: &str) {
        while known.len() > max_len {
            let victim = known
                .iter()
                .filter(|(_, d)| d.as_str() != current_day)
                .min_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)))
                .or_else(|| known.iter().min_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0))))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    known.remove(&k);
                }
                None => break,
            }
        }
    }
    /// Ensures `id` is tracked in `known_managed` when already seen or when no
    /// disk shard migration is possible; returns `true` when `register_managed_id`
    /// must run outside the `managed` lock to migrate persisted totals from `state`.
    fn ensure_managed_registered(&self, id: &str, day: &str) -> bool {
        if self.managed_predicate.read().unwrap_or_else(PoisonError::into_inner).is_some() {
            return false;
        }
        let mut known = self.known_managed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prev_day) = known.get_mut(id) {
            if day > prev_day.as_str() {
                *prev_day = day.to_string();
            }
            return false;
        }
        if self.dir.is_some() {
            return true;
        }
        self.insert_known_managed(&mut known, id, day);
        false
    }
    /// When no managed predicate is configured, remember an identity seen with
    /// `managed = true` and migrate any pre-restart persisted totals for it
    /// from the primary shard once.
    fn register_managed_id(&self, id: &str, day: &str) {
        if self.managed_predicate.read().unwrap_or_else(PoisonError::into_inner).is_some() {
            return;
        }
        let _migrating = self.migrating.lock().unwrap_or_else(PoisonError::into_inner);
        if self.managed_predicate.read().unwrap_or_else(PoisonError::into_inner).is_some() {
            return;
        }
        {
            let mut known = self.known_managed.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(prev_day) = known.get_mut(id) {
                if day > prev_day.as_str() {
                    *prev_day = day.to_string();
                }
                return;
            }
            if self.max_tracked_daily_ids() == 0 {
                return;
            }
        }
        if self.dir.is_some() {
            self.migrate_primary_to_managed(MigrateTarget::Single(id));
        }
        let mut known = self.known_managed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prev_day) = known.get_mut(id) {
            if day > prev_day.as_str() {
                *prev_day = day.to_string();
            }
        } else {
            self.insert_known_managed(&mut known, id, day);
        }
    }
    fn shard(&self, managed: bool) -> &Mutex<State> {
        if managed { &self.managed } else { &self.state }
    }
    fn read_day(dir: &Path, day: &str) -> Daily {
        Daily::read(dir, day).unwrap_or_else(|_| {
            eprintln!("Cannot load usage day; quarantining file and starting from zero.");
            // Best effort also covers unreadable files: exists() could hide a
            // permissions error. A missing file needs no quarantine.
            let _ = std::fs::rename(dir.join(format!("{day}.json")), dir.join(format!("{day}.json.bad-{}", now())));
            Daily::empty(day.into())
        })
    }
    /// Whether `day` is already loaded in memory for the given shard.
    pub(crate) fn has_day(&self, managed: bool, day: &str) -> bool {
        let state = self.shard(managed).lock().unwrap_or_else(PoisonError::into_inner);
        state.days.contains_key(day)
            && !(day > state.month.current.as_str() && same_month(&state.month.current, day) && !state.days.contains_key(&state.month.current))
    }
    /// Loads `day` (when `load_target` is true) and any closing day in the same
    /// month that needs rolling from disk outside any shard mutex so blocking
    /// I/O never stalls other requests.
    pub(crate) fn ensure_day(&self, managed: bool, day: &str) {
        self.ensure_days(managed, day, true);
    }
    fn ensure_days(&self, managed: bool, day: &str, load_target: bool) {
        let (need_day, closing) = {
            let state = self.shard(managed).lock().unwrap_or_else(PoisonError::into_inner);
            let need_day = load_target && !state.days.contains_key(day);
            let closing = (day > state.month.current.as_str() && same_month(&state.month.current, day) && !state.days.contains_key(&state.month.current))
                .then(|| state.month.current.clone());
            (need_day, closing)
        };
        if !need_day && closing.is_none() {
            return;
        }
        let load = |d: &str| {
            let mut daily = match &self.dir {
                Some(dir) => Self::read_day(dir, d),
                None => Daily::empty(d.into()),
            };
            daily.clients.retain(|id, _| self.belongs_to_managed(id) == managed);
            daily
        };
        let loaded_day = need_day.then(|| load(day));
        let loaded_closing = closing.as_deref().map(load);
        let mut state = self.shard(managed).lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(daily) = loaded_day {
            state.days.entry(day.into()).or_insert(daily);
        }
        if let (Some(c_day), Some(daily)) = (closing, loaded_closing) {
            state.days.entry(c_day).or_insert(daily);
        }
    }
    /// Locks `shard(managed)` after ensuring `day` (and any closing day) is loaded
    /// outside the mutex.
    fn lock_with_day(&self, managed: bool, day: &str) -> std::sync::MutexGuard<'_, State> {
        loop {
            self.ensure_days(managed, day, true);
            let state = self.shard(managed).lock().unwrap_or_else(PoisonError::into_inner);
            let has_day = state.days.contains_key(day);
            let has_closing = !(day > state.month.current.as_str() && same_month(&state.month.current, day) && !state.days.contains_key(&state.month.current));
            if has_day && has_closing {
                return state;
            }
        }
    }
    /// Locks `shard(managed)` after ensuring any closing day needed by `roll`
    /// is loaded outside the mutex, without inserting an empty entry for `day`.
    fn lock_for_roll(&self, managed: bool, day: &str) -> std::sync::MutexGuard<'_, State> {
        loop {
            self.ensure_days(managed, day, false);
            let state = self.shard(managed).lock().unwrap_or_else(PoisonError::into_inner);
            let has_closing = !(day > state.month.current.as_str() && same_month(&state.month.current, day) && !state.days.contains_key(&state.month.current));
            if has_closing {
                return state;
            }
        }
    }
    /// Moves the month on to `day`, closing the day it held: its admitted
    /// totals join the month's, or, in a new month, the month starts at zero.
    /// Caller must ensure `state.month.current` is loaded in `state.days` when
    /// `same_month(&closing, day)` holds (`lock_with_day`).
    fn roll(&self, state: &mut State, day: &str) {
        if day <= state.month.current.as_str() {
            return;
        }
        let closing = std::mem::replace(&mut state.month.current, day.into());
        if same_month(&closing, day) {
            let State { days, month, .. } = state;
            if let Some(closed_day) = days.get(&closing) {
                for (id, endpoints) in &closed_day.clients {
                    let n = admitted(endpoints);
                    if n > 0 {
                        let total = month.closed.entry(id.clone()).or_default();
                        *total = total.saturating_add(n);
                    }
                }
            }
        } else {
            state.month.closed.clear();
        }
        state.month.dirty = true;
        if state.managed {
            let cap = self.max_tracked_daily_ids();
            let mut live: HashSet<&str> = state.days.values().flat_map(|d| d.clients.keys().map(String::as_str)).collect();
            for b in state.buckets.iter().chain(&state.search_buckets) {
                if b.1.active.load(Ordering::Relaxed) > 0 {
                    live.insert(b.0.as_str());
                }
            }
            if let Some(retained) = &state.retained_ids {
                for id in retained {
                    live.insert(id.as_str());
                }
            }
            let mut known = self.known_managed.lock().unwrap_or_else(PoisonError::into_inner);
            known.retain(|id, last_day| live.contains(id.as_str()) || last_day.as_str() >= closing.as_str());
            Self::evict_known_managed(&mut known, cap, day);
        }
    }
    pub fn retain_managed_ids(&self, ids: HashSet<String>) {
        let mut state = self.managed.lock().unwrap_or_else(PoisonError::into_inner);
        state.buckets.retain(|id, bucket| ids.contains(id) || bucket.active.load(Ordering::Relaxed) > 0);
        state
            .search_buckets
            .retain(|id, bucket| ids.contains(id) || bucket.active.load(Ordering::Relaxed) > 0);
        // Also prevents an identity resolved just before a reload from recreating
        // a removed bucket after that reload. Keep busy buckets so a restored
        // account shares the count until all its in-flight leases finish.
        state.retained_ids = Some(ids);
    }
    #[doc(hidden)]
    pub fn begin(self: &Arc<Self>, identity: &Identity, endpoint: &str, kind: QueueKind, unix: u64, at: Instant) -> (Ticket, Result<Arc<Lease>, Limited>) {
        let day = day(unix);
        let past_ticket = |day: String| {
            (
                Ticket {
                    meter: self.clone(),
                    day,
                    client: identity.id.clone(),
                    shared: TicketState::new(endpoint),
                    admitted: false,
                    rate_charge: None,
                    daily_requests: None,
                    monthly_refuse_cap: None,
                    unix,
                    tracked: false,
                    managed: identity.managed,
                    search: kind == QueueKind::Search,
                },
                Err(Limited {
                    seconds: 1,
                    pool_busy: true,
                    code: "rate_limited",
                    message: "Shared keys are busy right now. Try again in a second.",
                }),
            )
        };
        let mut state = self.lock_with_day(identity.managed, &day);
        self.roll(&mut state, &day);
        if self.past_bound(&state, &day, &identity.id) {
            // No bucket, counter or tracked ticket for identities past the bound.
            return past_ticket(day);
        }
        if identity.managed && self.ensure_managed_registered(&identity.id, &day) {
            drop(state);
            self.register_managed_id(&identity.id, &day);
            state = self.lock_with_day(true, &day);
            self.roll(&mut state, &day);
            if self.past_bound(&state, &day, &identity.id) {
                return past_ticket(day);
            }
        }
        let daily_requests = state.days[&day].clients.get(&identity.id).map_or(0, admitted);
        let p = &identity.plan;
        // Only a plan that refuses past its monthly limit looks at the month:
        // closed days plus the current one's.
        let monthly = match p.over_monthly {
            Some(OverMonthly::Refuse) => p.monthly_requests.map(|cap| {
                #[cfg(test)]
                self.month_lookups.fetch_add(1, Ordering::Relaxed);
                let current = if day == state.month.current {
                    daily_requests
                } else {
                    state
                        .days
                        .get(&state.month.current)
                        .and_then(|d| d.clients.get(&identity.id))
                        .map_or(0, admitted)
                };
                (state.month.closed.get(&identity.id).copied().unwrap_or(0).saturating_add(current), cap)
            }),
            _ => None,
        };
        let search = kind == QueueKind::Search;
        let b = state.buckets_for(search).entry(identity.id.clone()).or_insert_with(|| Bucket::new(p, at));
        // Concurrent requests may reach this lock out of arrival order. Never
        // move the refill clock backwards and credit the same interval twice.
        let at = at.max(b.updated);
        // Plan edits take effect without resetting active permits. A new rate
        // starts at its burst; unrelated store rotations do not refill buckets.
        if b.rate != p.requests_per_second || b.burst != p.burst {
            b.tokens = f64::from(p.burst.unwrap_or(0));
            b.rate = p.requests_per_second;
            b.burst = p.burst;
            b.updated = at;
        }
        if let Some(rate) = p.requests_per_second {
            // Both loaders refuse a rate without a burst; were one let
            // through, a second's worth would be its burst.
            b.tokens = (b.tokens + at.saturating_duration_since(b.updated).as_secs_f64() * f64::from(rate)).min(f64::from(p.burst.unwrap_or(rate)));
        }
        b.updated = at;
        // The month before the day: its reset is the later one.
        let limit = if monthly.is_some_and(|(used, cap)| used >= cap) {
            Some(Limited {
                pool_busy: false,
                seconds: to_next_month(unix),
                code: "monthly_limit",
                message: "You've reached this month's request limit. It resets on the 1st at 00:00 UTC.",
            })
        } else if p.daily_requests.is_some_and(|cap| daily_requests >= cap) {
            Some(Limited {
                pool_busy: false,
                seconds: 86400 - unix % 86400,
                code: "rate_limited",
                message: "You've reached today's request limit. Try again after midnight UTC.",
            })
        } else if p.concurrent.is_some_and(|cap| b.active.load(Ordering::Relaxed) >= cap) {
            Some(Limited {
                pool_busy: false,
                seconds: 1,
                code: "rate_limited",
                message: "You have too many requests running. Try again in a second.",
            })
        } else if let Some(rate) = p.requests_per_second
            && b.tokens < 1.0
        {
            Some(Limited {
                pool_busy: false,
                seconds: ((1.0 - b.tokens) / f64::from(rate)).ceil().max(1.0) as u64,
                code: "rate_limited",
                message: "You're sending requests too quickly. Try again shortly.",
            })
        } else {
            None
        };
        let permit = if let Some(limit) = limit {
            Err(limit)
        } else {
            if p.requests_per_second.is_some() {
                b.tokens -= 1.0;
            }
            b.active.fetch_add(1, Ordering::Relaxed);
            self.active.fetch_add(1, Ordering::Relaxed);
            Ok(Arc::new(Lease {
                active: b.active.clone(),
                total: self.active.clone(),
            }))
        };
        let ticket = Ticket {
            meter: self.clone(),
            day,
            client: identity.id.clone(),
            shared: TicketState::new(endpoint),
            admitted: permit.is_ok(),
            rate_charge: p.requests_per_second.zip(p.burst),
            daily_requests: p.daily_requests,
            monthly_refuse_cap: matches!(p.over_monthly, Some(OverMonthly::Refuse)).then_some(p.monthly_requests).flatten(),
            unix,
            tracked: true,
            managed: identity.managed,
            search,
        };
        let count = ticket.counts_for(&mut state, endpoint);
        count.requests = count.requests.saturating_add(1);
        if ticket.admitted {
            count.admitted = count.admitted.saturating_add(1);
            state.admitted_changed(&ticket.day, &ticket.client, true);
        }
        (ticket, permit)
    }
    /// A managed identity this meter keeps no count for: past the day's
    /// bound on tracked ids, or no longer on the retained id list.
    fn past_bound(&self, state: &State, day: &str, id: &str) -> bool {
        let cap = self.max_tracked_daily_ids();
        state.managed
            && ((!state.days[day].clients.contains_key(id) && state.days[day].clients.len() >= cap)
                || state.retained_ids.as_ref().is_some_and(|ids| !ids.contains(id)))
    }
    /// A request refused before `begin` (an endpoint gate, `code`
    /// `not_in_plan`): counted as a request, its 403 answer and the
    /// rejection, never admitted, so it spends no daily or monthly count,
    /// no rate token and no concurrency.
    pub(crate) fn refused(self: &Arc<Self>, identity: &Identity, endpoint: &str, kind: QueueKind, unix: u64, code: &'static str) {
        let day = day(unix);
        let mut state = self.lock_with_day(identity.managed, &day);
        self.roll(&mut state, &day);
        if self.past_bound(&state, &day, &identity.id) {
            return;
        }
        if identity.managed && self.ensure_managed_registered(&identity.id, &day) {
            drop(state);
            self.register_managed_id(&identity.id, &day);
            state = self.lock_with_day(true, &day);
            self.roll(&mut state, &day);
            if self.past_bound(&state, &day, &identity.id) {
                return;
            }
        }
        let ticket = Ticket {
            meter: self.clone(),
            day,
            client: identity.id.clone(),
            shared: TicketState::new(endpoint),
            admitted: false,
            rate_charge: None,
            daily_requests: None,
            monthly_refuse_cap: None,
            unix,
            tracked: true,
            managed: identity.managed,
            search: kind == QueueKind::Search,
        };
        let c = ticket.counts_for(&mut state, endpoint);
        c.requests = c.requests.saturating_add(1);
        drop(state);
        ticket.answer(403, Some(code));
    }
    #[cfg(test)]
    pub(crate) fn unauthenticated(self: &Arc<Self>) {
        self.unauthenticated_at(now());
    }
    pub(crate) fn unauthenticated_at(self: &Arc<Self>, unix: u64) {
        let ticket = Ticket {
            meter: self.clone(),
            day: day(unix),
            client: "_unauthenticated".into(),
            shared: TicketState::new("all"),
            admitted: false,
            rate_charge: None,
            daily_requests: None,
            monthly_refuse_cap: None,
            unix,
            tracked: true,
            managed: false,
            search: false,
        };
        let mut state = self.lock_with_day(false, &ticket.day);
        let c = ticket.counts_for(&mut state, "all");
        c.requests = c.requests.saturating_add(1);
        drop(state);
        ticket.answer(401, Some("auth"));
    }
    pub fn flush(&self) -> Result<()> {
        self.flush_at(now())
    }
    fn flush_at(&self, unix: u64) -> Result<()> {
        self.flush_with(unix, |_| {})
    }
    fn flush_with(&self, unix: u64, snapshotting: impl Fn(bool)) -> Result<()> {
        let today = day(unix);
        let Some(dir) = &self.dir else {
            let yesterday = day(unix.saturating_sub(86400));
            for managed in [false, true] {
                let mut state = self.lock_for_roll(managed, &today);
                // The month's current day is never older than yesterday, so never evicted.
                self.roll(&mut state, &today);
                state.days.retain(|day, _| day >= &yesterday);
                state.dirty.retain(|day| day >= &yesterday);
            }
            return Ok(());
        };
        // Serialize flushes; snapshot each counter map separately before writing.
        let _flushing = self.flushing.lock().unwrap_or_else(PoisonError::into_inner);
        // Managed shard cloning never takes the lock used by primary clients.
        // A day closes at the first flush after midnight, whether or not a
        // request has come since.
        let mut dirty = HashSet::new();
        let mut month_dirty = false;
        for managed in [false, true] {
            let mut state = self.lock_for_roll(managed, &today);
            self.roll(&mut state, &today);
            // A closed day's file rewritten (late work or a late answer)
            // rewrites the month file too, so their stamps still match.
            let current = &state.month.current;
            month_dirty |= state.month.dirty || state.dirty.iter().any(|d| d < current && same_month(d, current));
            dirty.extend(state.dirty.iter().cloned());
        }
        // A late completion can dirty a day evicted from the other map. Read
        // that persisted half outside both locks, before clearing any dirty flags.
        // Unlike admission recovery, a flush read error must not quarantine its
        // destination and turn a failed write into an apparently successful one.
        let mut recovered = Vec::new();
        for lock in [&self.state, &self.managed] {
            let (managed, missing) = {
                let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                (
                    state.managed,
                    dirty.iter().filter(|day| !state.days.contains_key(*day)).cloned().collect::<Vec<_>>(),
                )
            };
            let mut days = BTreeMap::new();
            for day in missing {
                let mut daily = Daily::read(dir, &day)?;
                daily.clients.retain(|id, _| self.belongs_to_managed(id) == managed);
                days.insert(day, daily);
            }
            recovered.push(days);
        }
        let mut snapshots = BTreeMap::<String, Daily>::new();
        // Each half's month, taken with its days so the two agree.
        let mut months = Vec::new();
        for (lock, recovered) in [&self.state, &self.managed].into_iter().zip(recovered) {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            for (day, daily) in recovered {
                state.days.entry(day).or_insert(daily);
            }
            snapshotting(state.managed);
            if month_dirty {
                months.push((state.month.current.clone(), state.month.closed.clone()));
                state.month.dirty = false;
            }
            for day in &dirty {
                let target = &mut snapshots.entry(day.clone()).or_insert_with(|| Daily::empty(day.clone())).clients;
                for (id, endpoints) in &state.days[day].clients {
                    merge_endpoints(target.entry(id.clone()).or_default(), endpoints.clone());
                }
                state.dirty.remove(day);
            }
        }
        for day in &dirty {
            let counts = &snapshots[day];
            let result = serde_json::to_vec_pretty(counts)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| atomic_write(&dir.join(format!("{}.json", counts.day)), &bytes, 0o644, false));
            if let Err(error) = result {
                // Retry both halves, including a partial write, without losing
                // updates made since the snapshots were taken.
                for lock in [&self.state, &self.managed] {
                    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    state.dirty.extend(dirty.iter().cloned());
                    state.month.dirty |= month_dirty;
                }
                return Err(error);
            }
        }
        // After the day files: it records them as they now are.
        if let [(current, ordinary), (managed_current, managed)] = &months[..] {
            let result = if current == managed_current {
                let mut combined = BTreeMap::<String, u64>::new();
                for (id, &n) in ordinary.iter().chain(managed) {
                    let total = combined.entry(id.clone()).or_default();
                    *total = total.saturating_add(n);
                }
                MonthFile::write(dir, current, combined)
            } else {
                // A request rolled one half past midnight between the snapshots: next time.
                Ok(())
            };
            if current != managed_current || result.is_err() {
                for lock in [&self.state, &self.managed] {
                    lock.lock().unwrap_or_else(PoisonError::into_inner).month.dirty = true;
                }
            }
            result?;
        }
        let yesterday = day(unix.saturating_sub(86400));
        for lock in [&self.state, &self.managed] {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let State { days, dirty, .. } = &mut *state;
            days.retain(|day, _| day >= &yesterday || dirty.contains(day));
        }
        Ok(())
    }
    pub fn active(&self) -> u64 {
        self.active.load(Ordering::Relaxed)
    }
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn bucket_ids(&self, managed: bool) -> HashSet<String> {
        let lock = self.shard(managed);
        lock.lock().unwrap_or_else(PoisonError::into_inner).buckets.keys().cloned().collect()
    }
    pub fn persistent(&self) -> bool {
        self.dir.is_some()
    }
}
fn merge_endpoints(into: &mut BTreeMap<String, Counts>, from: BTreeMap<String, Counts>) {
    for (ep, c) in from {
        let t = into.entry(ep).or_default();
        t.requests = t.requests.saturating_add(c.requests);
        t.admitted = t.admitted.saturating_add(c.admitted);
        t.legs = t.legs.saturating_add(c.legs);
        t.settled = t.settled.saturating_add(c.settled);
        t.engine_ms = t.engine_ms.saturating_add(c.engine_ms);
        for (k, v) in c.answers {
            let n = t.answers.entry(k).or_default();
            *n = n.saturating_add(v);
        }
        for (k, v) in c.rejections {
            let n = t.rejections.entry(k).or_default();
            *n = n.saturating_add(v);
        }
    }
}
impl Ticket {
    fn counts_for<'a>(&self, state: &'a mut State, endpoint: &str) -> &'a mut Counts {
        state.dirty.insert(self.day.clone());
        state
            .days
            .get_mut(&self.day)
            .unwrap()
            .clients
            .entry(self.client.clone())
            .or_default()
            .entry(endpoint.into())
            .or_default()
    }
    pub fn answer(&self, status: u16, code: Option<&str>) {
        if !self.tracked {
            return;
        }
        let mut state = self.meter.lock_with_day(self.managed, &self.day);
        let shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let c = self.counts_for(&mut state, &shared.endpoint);
        // A request gate's or a size gate's refusal gives the count back as a 429 does.
        let gated = status == 403 && matches!(code, Some("not_in_plan" | "plan_limit"));
        if self.admitted && (status == 429 || (status == 503 && code == Some("busy")) || gated) {
            c.admitted = c.admitted.saturating_sub(1);
            state.admitted_changed(&self.day, &self.client, false);
        }
        if self.admitted
            && status == 429
            && code == Some("pool_busy")
            && let Some((rate, burst)) = self.rate_charge
            && let Some(bucket) = state.buckets_for(self.search).get_mut(&self.client)
            && bucket.rate == Some(rate)
            && bucket.burst == Some(burst)
        {
            bucket.tokens = (bucket.tokens + 1.0).min(f64::from(burst));
        }
        let c = self.counts_for(&mut state, &shared.endpoint);
        let key = if status >= 500 {
            "5xx".into()
        } else if status >= 400 {
            format!(
                "4xx:{}",
                if code == Some("pool_busy") {
                    "rate_limited"
                } else {
                    code.unwrap_or("bad_request")
                }
            )
        } else {
            status.to_string()
        };
        let n = c.answers.entry(key).or_default();
        *n = n.saturating_add(1);
        if let Some(
            reason @ ("rate_limited" | "monthly_limit" | "not_in_plan" | "plan_limit" | "origin_not_allowed" | "busy" | "pool_busy" | "auth" | "unauthorized"),
        ) = code
        {
            // The ledger keeps its own name for a refused key.
            let reason = if reason == "unauthorized" { "auth" } else { reason };
            let n = c.rejections.entry(reason.into()).or_default();
            *n = n.saturating_add(1);
        }
    }
    /// Counts this request under `endpoint` rather than the one it began
    /// under: one its body decided (`Label`), known only once the handler
    /// has answered. Its bucket stays the one it began in, and the daily
    /// count is unchanged; an entry it leaves empty goes.
    pub(crate) fn relabel(&mut self, endpoint: &str) {
        if !self.tracked {
            self.shared.lock().unwrap_or_else(PoisonError::into_inner).endpoint = endpoint.into();
            return;
        }
        let mut state = self.meter.lock_with_day(self.managed, &self.day);
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if shared.endpoint == endpoint {
            return;
        }
        let old_endpoint = std::mem::replace(&mut shared.endpoint, endpoint.into());
        let (legs, settled, engine_ms) = (shared.legs, shared.settled, shared.engine_ms);
        let c = self.counts_for(&mut state, &old_endpoint);
        c.requests = c.requests.saturating_sub(1);
        if self.admitted {
            c.admitted = c.admitted.saturating_sub(1);
        }
        c.legs = c.legs.saturating_sub(legs);
        c.settled = c.settled.saturating_sub(settled);
        c.engine_ms = c.engine_ms.saturating_sub(engine_ms);
        let empty = c.requests == 0 && c.admitted == 0 && c.answers.is_empty() && c.rejections.is_empty() && c.legs == 0 && c.settled == 0 && c.engine_ms == 0;
        if empty && let Some(endpoints) = state.days.get_mut(&self.day).and_then(|d| d.clients.get_mut(&self.client)) {
            endpoints.remove(&old_endpoint);
        }
        let c = self.counts_for(&mut state, &shared.endpoint);
        c.requests = c.requests.saturating_add(1);
        if self.admitted {
            c.admitted = c.admitted.saturating_add(1);
        }
        c.legs = c.legs.saturating_add(legs);
        c.settled = c.settled.saturating_add(settled);
        c.engine_ms = c.engine_ms.saturating_add(engine_ms);
    }
    /// Reserves `extra` additional daily/monthly quota units atomically against
    /// this ticket's client and arrival day without consuming extra rate/burst
    /// tokens or concurrency slots.
    ///
    /// Returns a no-op guard when `extra == 0` or the ticket is untracked or
    /// was not admitted. Refusals leave all counters untouched.
    pub fn charge_extra_quota(&self, extra: u64) -> Result<ExtraQuotaGuard, Limited> {
        if extra == 0 || !self.tracked || !self.admitted {
            return Ok(ExtraQuotaGuard::noop());
        }
        let mut state = self.meter.lock_with_day(self.managed, &self.day);
        let daily_requests = state.days[&self.day].clients.get(&self.client).map_or(0, admitted);
        let monthly = self.monthly_refuse_cap.map(|cap| {
            #[cfg(test)]
            self.meter.month_lookups.fetch_add(1, Ordering::Relaxed);
            let current = if self.day == state.month.current {
                daily_requests
            } else {
                state
                    .days
                    .get(&state.month.current)
                    .and_then(|d| d.clients.get(&self.client))
                    .map_or(0, admitted)
            };
            (state.month.closed.get(&self.client).copied().unwrap_or(0).saturating_add(current), cap)
        });
        // The month before the day: its reset is the later one.
        if monthly.is_some_and(|(used, cap)| extra > cap.saturating_sub(used)) {
            return Err(Limited {
                pool_busy: false,
                seconds: to_next_month(self.unix),
                code: "monthly_limit",
                message: "You've reached this month's request limit. It resets on the 1st at 00:00 UTC.",
            });
        }
        if self.daily_requests.is_some_and(|cap| extra > cap.saturating_sub(daily_requests)) {
            return Err(Limited {
                pool_busy: false,
                seconds: 86400 - self.unix % 86400,
                code: "rate_limited",
                message: "You've reached today's request limit. Try again after midnight UTC.",
            });
        }
        let endpoint = self.shared.lock().unwrap_or_else(PoisonError::into_inner).endpoint.clone();
        let count = self.counts_for(&mut state, &endpoint);
        count.requests = count.requests.saturating_add(extra);
        count.admitted = count.admitted.saturating_add(extra);
        state.admitted_changed_by(&self.day, &self.client, extra, true);
        Ok(ExtraQuotaGuard {
            reservation: Some(ExtraQuotaReservation {
                meter: self.meter.clone(),
                day: self.day.clone(),
                client: self.client.clone(),
                endpoint,
                managed: self.managed,
                extra,
            }),
        })
    }
    pub fn work(&self, legs: u64, settled: u64, ms: u64) {
        if !self.tracked {
            return;
        }
        let mut state = self.meter.lock_with_day(self.managed, &self.day);
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        shared.legs = shared.legs.saturating_add(legs);
        shared.settled = shared.settled.saturating_add(settled);
        shared.engine_ms = shared.engine_ms.saturating_add(ms);
        let c = self.counts_for(&mut state, &shared.endpoint);
        c.legs = c.legs.saturating_add(legs);
        c.settled = c.settled.saturating_add(settled);
        c.engine_ms = c.engine_ms.saturating_add(ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Temp;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::time::Duration;

    fn client() -> Identity {
        Identity::new("test", Plan::internal())
    }

    #[test]
    fn places_have_their_own_rate_but_share_the_daily_count() {
        let meter = Meter::open(None).unwrap();
        let key = Identity::new(
            "c_rated",
            Plan {
                requests_per_second: Some(1),
                burst: Some(1),
                daily_requests: Some(3),
                concurrent: Some(1),
                internal: false,
                driving: false,
                monthly_requests: None,
                over_monthly: None,
            },
        );
        let at = Instant::now();
        // One route and one search in the same instant: each its own bucket.
        let (_, route) = meter.begin(&key, "/v1/route", crate::admission::QueueKind::Routing, now(), at);
        let route = route.ok().expect("the route");
        let (_, search) = meter.begin(&key, "/v1/places/search", crate::admission::QueueKind::Search, now(), at);
        let search = search.ok().expect("a search doesn't wait on the route's rate or concurrency");
        drop(search);
        // Tags share the search bucket, including its rate and concurrency.
        let (_, again) = meter.begin(&key, "/v1/places/tags", crate::admission::QueueKind::Search, now(), at);
        assert_eq!(again.err().map(|l| l.message), Some("You're sending requests too quickly. Try again shortly."));
        drop(route);
        // The daily count is one: two admitted so far, the third the last.
        let later = at + std::time::Duration::from_secs(5);
        let (_, tile) = meter.begin(&key, "/v1/places/tiles", crate::admission::QueueKind::Search, now(), later);
        drop(tile.ok().expect("the third request"));
        let (_, route) = meter.begin(
            &key,
            "/v1/route",
            crate::admission::QueueKind::Routing,
            now(),
            later + std::time::Duration::from_secs(5),
        );
        assert_eq!(
            route.err().map(|l| l.message),
            Some("You've reached today's request limit. Try again after midnight UTC.")
        );
    }

    #[test]
    fn managed_lock_and_flush_do_not_block_ordinary_accounting() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let t = Temp::new();
        let meter = Meter::open(Some(t.0.clone())).unwrap();
        let ordinary = client();
        let managed = Identity::new("ext_0123456789abcdef", Plan::internal()).with_managed(true);
        let (ticket, lease) = meter.begin(&managed, "route", crate::admission::QueueKind::Routing, now(), Instant::now());
        drop(lease);
        ticket.work(1, 2, 3);
        std::thread::scope(|scope| {
            // Pause the real flush while it holds the managed snapshot lock.
            let (started_tx, started_rx) = channel();
            let (release_tx, release_rx) = channel();
            let meter_ref = &meter;
            let flushing = scope.spawn(move || {
                meter_ref
                    .flush_with(now(), |is_managed| {
                        if is_managed {
                            started_tx.send(()).unwrap();
                            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                    })
                    .unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let (done_tx, done_rx) = channel();
            scope.spawn(move || {
                let (ticket, lease) = meter_ref.begin(&ordinary, "route", crate::admission::QueueKind::Routing, now(), Instant::now());
                ticket.work(1, 5, 7);
                ticket.answer(200, None);
                drop(lease);
                done_tx.send(()).unwrap();
            });
            let result = done_rx.recv_timeout(Duration::from_secs(2));
            release_tx.send(()).unwrap();
            result.expect("managed accounting or flush blocked a client");
            flushing.join().unwrap();
        });
        meter.flush().unwrap();
        let daily = Daily::read(&t.0, &today()).unwrap();
        assert_eq!(daily.clients["test"]["route"].settled, 5);
        assert_eq!(daily.clients[&managed.id]["route"].settled, 2);
        // Recovery and a late update must preserve both halves of an evicted day.
        let tomorrow = now() + 3 * 86400;
        meter.flush_at(tomorrow).unwrap();
        assert!(meter.state.lock().unwrap().days.is_empty());
        assert!(meter.managed.lock().unwrap().days.is_empty());
        ticket.work(1, 11, 13);
        meter.flush_at(tomorrow).unwrap();
        let recovered = Meter::open(Some(t.0.clone())).unwrap();
        let daily = Daily::read(&t.0, &today()).unwrap();
        assert_eq!(daily.clients["test"]["route"].settled, 5);
        assert_eq!(daily.clients[&managed.id]["route"].settled, 13);
        let (ticket, lease) = recovered.begin(&managed, "route", crate::admission::QueueKind::Routing, now(), Instant::now());
        drop(lease);
        ticket.answer(200, None);
        recovered.flush().unwrap();
        let daily = Daily::read(&t.0, &today()).unwrap();
        assert_eq!(daily.clients["test"]["route"].settled, 5);
        assert_eq!(daily.clients[&managed.id]["route"].requests, 2);
    }

    #[test]
    fn day_matches_chrono_across_leap_years_and_boundaries() {
        for unix in [
            0u64,
            86_399,
            86_400,
            951_782_400,   // 2000-02-29
            951_868_800,   // 2000-03-01
            1_709_164_800, // 2024-02-29
            1_794_787_200, // 2026-11-16
            4_107_456_000, // 2100-02-28 (non-leap century)
            4_107_542_400, // 2100-03-01
        ] {
            let expected = chrono::DateTime::from_timestamp(unix as i64, 0).unwrap().format("%Y-%m-%d").to_string();
            assert_eq!(day(unix), expected, "unix={unix}");
        }
    }

    #[test]
    fn max_tracked_daily_ids_is_configurable() {
        let meter = Meter::open(None).unwrap().with_max_tracked_daily_ids(2);
        assert_eq!(meter.max_tracked_daily_ids(), 2);
        let plan = Plan::internal();
        let unix = now();
        for i in 0..2 {
            let who = Identity::new(format!("ext_{i}"), plan.clone()).with_managed(true);
            let (_, lease) = meter.begin(&who, "/v1/route", crate::admission::QueueKind::Routing, unix, Instant::now());
            assert!(lease.is_ok());
        }
        // Rotating past the cap must not grow known_managed past max_tracked_daily_ids.
        for i in 2..10 {
            let extra = Identity::new(format!("ext_{i}"), plan.clone()).with_managed(true);
            let (_, lease) = meter.begin(&extra, "/v1/route", crate::admission::QueueKind::Routing, unix, Instant::now());
            assert!(lease.err().is_some_and(|l| l.pool_busy));
            meter.refused(&extra, "/v1/route", crate::admission::QueueKind::Routing, unix, "not_in_plan");
        }
        assert!(meter.known_managed.lock().unwrap().len() <= 2);
        // Rolling over across days also keeps known_managed bounded to the cap.
        for day_offset in 1..=3 {
            let next_unix = unix + day_offset * 86400;
            for i in 0..5 {
                let who = Identity::new(format!("ext_d{day_offset}_{i}"), plan.clone()).with_managed(true);
                let _ = meter.begin(&who, "/v1/route", crate::admission::QueueKind::Routing, next_unix, Instant::now());
            }
            assert!(meter.known_managed.lock().unwrap().len() <= 2);
        }
    }

    #[test]
    fn poisoned_counter_and_flush_locks_recover_including_lease_drop() {
        let t = Temp::new();
        let meter = Meter::open(Some(t.0.clone())).unwrap();
        let (ticket, lease) = meter.begin(&client(), "route", crate::admission::QueueKind::Routing, now(), Instant::now());
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = meter.state.lock().unwrap_or_else(PoisonError::into_inner);
                panic!("poison counters");
            }))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = meter.flushing.lock().unwrap_or_else(PoisonError::into_inner);
                panic!("poison flushing");
            }))
            .is_err()
        );
        ticket.work(1, 2, 3);
        ticket.answer(200, None);
        drop(lease);
        assert_eq!(meter.active(), 0);
        meter.unauthenticated();
        meter.flush().unwrap();
        assert!(
            meter
                .begin(&client(), "route", crate::admission::QueueKind::Routing, now(), Instant::now())
                .1
                .is_ok()
        );
        assert_eq!(Daily::read(&t.0, &today()).unwrap().clients["test"]["route"].settled, 2);
    }

    #[test]
    fn flush_without_persistence_evicts_old_days_in_both_maps() {
        let unix = 1_700_006_400;
        let meter = Meter::open_at(None, unix).unwrap();
        let managed = Identity::new("ext_0123456789abcdef", Plan::internal()).with_managed(true);
        let mut old = Vec::new();
        for offset in 0..4 {
            for identity in [&client(), &managed] {
                let (ticket, lease) = meter.begin(identity, "route", crate::admission::QueueKind::Routing, unix + offset * 86400, Instant::now());
                drop(lease);
                ticket.answer(200, None);
                if offset == 0 {
                    old.push(ticket);
                }
            }
        }
        let flush_time = unix + 3 * 86400;
        meter.flush_at(flush_time).unwrap();
        let retained = [day(unix + 2 * 86400), day(flush_time)];
        for lock in [&meter.state, &meter.managed] {
            let state = lock.lock().unwrap();
            assert_eq!(state.days.keys().cloned().collect::<Vec<_>>(), retained);
            assert_eq!(state.dirty, HashSet::from(retained.clone()));
            for daily in state.days.values() {
                assert_eq!(daily.clients.len(), 1);
                let count = &daily.clients.values().next().unwrap()["route"];
                assert_eq!(count.requests, 1);
                assert_eq!(count.answers["200"], 1);
            }
        }
        // A late completion can recreate an old day; the next flush evicts it.
        for ticket in old {
            ticket.work(1, 2, 3);
        }
        meter.flush_at(flush_time).unwrap();
        for lock in [&meter.state, &meter.managed] {
            let state = lock.lock().unwrap();
            assert_eq!(state.days.keys().cloned().collect::<Vec<_>>(), retained);
            assert_eq!(state.dirty, HashSet::from(retained.clone()));
        }
    }

    #[test]
    fn successful_flush_evicts_old_clean_days_and_late_work_reloads_them() {
        let t = Temp::new();
        let unix = 1_700_006_400;
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
        let (old, lease) = meter.begin(&client(), "route", crate::admission::QueueKind::Routing, unix, Instant::now());
        drop(lease);
        old.work(1, 2, 3);
        for offset in [86400, 172800] {
            let _ = meter.begin(&client(), "route", crate::admission::QueueKind::Routing, unix + offset, Instant::now());
        }
        meter.flush_at(unix + 172800).unwrap();
        {
            let state = meter.state.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(state.days.len(), 2);
            assert!(!state.days.contains_key(&day(unix)));
            assert!(state.days.contains_key(&day(unix + 86400)));
        }
        old.work(1, 5, 3);
        assert!(meter.state.lock().unwrap_or_else(PoisonError::into_inner).dirty.contains(&day(unix)));
        // A failed flush retains the dirty old day for retry.
        let path = t.0.join(format!("{}.json", day(unix)));
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(meter.flush_at(unix + 172800).is_err());
        assert!(meter.state.lock().unwrap_or_else(PoisonError::into_inner).days.contains_key(&day(unix)));
        std::fs::remove_dir(&path).unwrap();
        meter.flush_at(unix + 172800).unwrap();
        assert!(!meter.state.lock().unwrap_or_else(PoisonError::into_inner).days.contains_key(&day(unix)));
        assert_eq!(Daily::read(&t.0, &day(unix)).unwrap().clients["test"]["route"].settled, 7);
    }

    fn identity_for(plan: Plan) -> Identity {
        Identity::new("second", plan)
    }

    #[test]
    fn token_bucket_clock_refill_and_plan_updates() {
        let meter = Meter::open(None).unwrap();
        let at = Instant::now();
        let mut client = identity_for(Plan {
            requests_per_second: Some(2),
            burst: Some(2),
            ..Plan::internal()
        });
        for _ in 0..2 {
            assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.is_ok());
        }
        let limited = meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.err().unwrap();
        assert_eq!(limited.seconds, 1);
        assert!(
            meter
                .begin(&client, "route", crate::admission::QueueKind::Routing, 0, at + Duration::from_millis(499))
                .1
                .is_err()
        );
        assert!(
            meter
                .begin(&client, "route", crate::admission::QueueKind::Routing, 0, at + Duration::from_millis(500))
                .1
                .is_ok()
        );
        assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.is_err());
        assert!(
            meter
                .begin(&client, "route", crate::admission::QueueKind::Routing, 0, at + Duration::from_millis(600))
                .1
                .is_err(),
            "out-of-order arrivals must not refill twice"
        );
        client.plan.requests_per_second = None;
        client.plan.burst = None;
        assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, at).1.is_ok());
    }

    #[test]
    fn daily_quota_persists_and_rolls_over_at_utc_midnight() {
        let t = Temp::new();
        let unix = 1_700_006_399;
        let midnight = unix / 86400 * 86400 + 86400;
        let client = identity_for(Plan {
            daily_requests: Some(1),
            ..Plan::internal()
        });
        let at = Instant::now();
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
        let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
        assert!(lease.is_ok());
        drop(lease);
        ticket.answer(200, None);
        ticket.work(2, 1234, 10);
        meter.flush().unwrap();
        drop(meter);
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
        let (reject, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
        assert_eq!(lease.err().unwrap().seconds, midnight - unix);
        reject.answer(429, Some("rate_limited"));
        assert!(meter.begin(&client, "route", crate::admission::QueueKind::Routing, midnight, at).1.is_ok());
        meter.flush().unwrap();
        let old = Daily::read(&t.0, &day(unix)).unwrap();
        let new = Daily::read(&t.0, &day(midnight)).unwrap();
        assert_eq!(old.clients["second"]["route"].requests, 2);
        assert_eq!(new.clients["second"]["route"].requests, 1);
        assert_eq!(old.clients["second"]["route"].settled, 1234);
        assert_eq!(std::fs::metadata(t.0.join(format!("{}.json", day(unix)))).unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    fn late_work_is_charged_to_arrival_day_and_failed_flush_retries() {
        let t = Temp::new();
        let client = identity_for(Plan::internal());
        let midnight = 1_700_006_400 / 86400 * 86400;
        let at = Instant::now();
        let meter = Meter::open_at(Some(t.0.clone()), midnight - 1).unwrap();
        let (old, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, midnight - 1, at);
        drop(lease);
        let (new, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, midnight, at);
        drop(lease);
        old.work(2, 100, 2);
        old.answer(200, None);
        new.work(1, 10, 1);
        new.answer(500, Some("fault"));
        let old_path = t.0.join(format!("{}.json", day(midnight - 1)));
        std::fs::create_dir(&old_path).unwrap();
        assert!(meter.flush().is_err());
        std::fs::remove_dir(old_path).unwrap();
        meter.flush().unwrap();
        assert_eq!(Daily::read(&t.0, &day(midnight - 1)).unwrap().clients["second"]["route"].settled, 100);
        assert_eq!(Daily::read(&t.0, &day(midnight)).unwrap().clients["second"]["route"].settled, 10);
        let bad = t.0.join(format!("{}.json", day(midnight)));
        std::fs::write(bad, b"{bad").unwrap();
        assert!(Meter::open_at(Some(t.0.clone()), midnight).is_ok());
    }

    #[test]
    fn unreadable_usage_days_fail_open_at_startup_and_midnight() {
        let unix = 1_700_006_399;
        let midnight = unix / 86400 * 86400 + 86400;
        for startup in [true, false] {
            for bad in ["json", "version", "day", "directory", "permissions"] {
                let t = Temp::new();
                let when = if startup { unix } else { midnight };
                let d = day(when);
                let path = t.0.join(format!("{d}.json"));
                let meter = (!startup).then(|| Meter::open_at(Some(t.0.clone()), unix).unwrap());
                match bad {
                    "json" => std::fs::write(&path, b"{bad").unwrap(),
                    "version" => std::fs::write(&path, serde_json::json!({"version":2,"day":d,"clients":{}}).to_string()).unwrap(),
                    "day" => std::fs::write(&path, r#"{"version":1,"day":"1970-01-01","clients":{}}"#).unwrap(),
                    "directory" => std::fs::create_dir(&path).unwrap(),
                    _ => {
                        // SAFETY: geteuid has no preconditions and always succeeds.
                        if unsafe { libc::geteuid() } == 0 {
                            continue;
                        }
                        std::fs::write(&path, serde_json::json!({"version":1,"day":d,"clients":{}}).to_string()).unwrap();
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o0)).unwrap();
                    }
                }
                let meter = meter.unwrap_or_else(|| Meter::open_at(Some(t.0.clone()), when).unwrap());
                let (ticket, lease) = meter.begin(
                    &identity_for(Plan::internal()),
                    "route",
                    crate::admission::QueueKind::Routing,
                    when,
                    Instant::now(),
                );
                assert!(lease.is_ok());
                ticket.answer(200, None);
                assert!(!path.exists(), "{bad}, startup={startup}");
                let quarantined = std::fs::read_dir(&t.0)
                    .unwrap()
                    .filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().starts_with(&format!("{d}.json.bad-")))
                    .count();
                assert_eq!(quarantined, 1);
                meter.flush().unwrap();
                let c = Daily::read(&t.0, &d).unwrap();
                assert_eq!(c.clients["second"]["route"].requests, 1);
            }
        }
    }

    #[test]
    fn rejected_attempts_leave_daily_quota_and_legacy_daily_files_load() {
        let t = Temp::new();
        let unix = now();
        let at = Instant::now();
        let meter = Meter::open(Some(t.0.clone())).unwrap();
        let client = identity_for(Plan {
            daily_requests: Some(3),
            requests_per_second: Some(1),
            burst: Some(1),
            ..Plan::internal()
        });
        let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
        assert!(lease.is_ok());
        drop(lease);
        ticket.answer(200, None);
        for _ in 0..1000 {
            let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at);
            assert!(lease.is_err());
            ticket.answer(429, Some("rate_limited"));
        }
        for seconds in 1..=2 {
            let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, unix, at + Duration::from_secs(seconds));
            assert!(lease.is_ok(), "rate hammer must leave remaining daily quota");
            drop(lease);
            ticket.answer(200, None);
        }
        assert!(
            meter
                .begin(&client, "route", crate::admission::QueueKind::Routing, unix, at + Duration::from_secs(3))
                .1
                .is_err()
        );
        meter.flush().unwrap();
        let file = t.0.join(format!("{}.json", day(unix)));
        let mut d: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(d["version"], 1);
        assert_eq!(d["clients"]["second"]["route"]["requests"], 1004);
        assert_eq!(d["clients"]["second"]["route"]["admitted"], 3);
        d["clients"]["second"]["route"].as_object_mut().unwrap().remove("admitted");
        std::fs::write(file, d.to_string()).unwrap();
        let old = Daily::read(&t.0, &day(unix)).unwrap();
        assert_eq!(old.clients["second"]["route"].admitted, 0);
    }

    #[test]
    fn all_rejected_admissions_refund_daily_quota() {
        let meter = Meter::open(None).unwrap();
        let client = identity_for(Plan {
            daily_requests: Some(1),
            ..Plan::internal()
        });
        for (status, code) in [(429, None), (429, Some("anything")), (503, Some("busy"))] {
            let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, Instant::now());
            assert!(lease.is_ok());
            drop(lease);
            ticket.answer(status, code);
        }
        let (ticket, lease) = meter.begin(&client, "route", crate::admission::QueueKind::Routing, 0, Instant::now());
        assert!(lease.is_ok());
        drop(lease);
        ticket.answer(503, Some("fault"));
        assert!(
            meter
                .begin(&client, "route", crate::admission::QueueKind::Routing, 0, Instant::now())
                .1
                .is_err()
        );
    }

    #[tokio::test]
    async fn shutdown_drain_has_a_deadline_and_still_flushes() {
        let t = Temp::new();
        let meter = Meter::open(Some(t.0.clone())).unwrap();
        let (ticket, lease) = meter.begin(
            &identity_for(Plan::internal()),
            "route",
            crate::admission::QueueKind::Routing,
            now(),
            Instant::now(),
        );
        ticket.work(1, 3, 2);
        assert_eq!(meter.active(), 1);
        tokio::time::timeout(Duration::from_secs(1), crate::drain_usage(&meter, Duration::from_millis(40)))
            .await
            .unwrap();
        assert_eq!(meter.active(), 1, "deadline must not require the worker to finish");
        assert_eq!(Daily::read(&t.0, &today()).unwrap().clients["second"]["route"].settled, 3);
        drop(lease);
        tokio::time::timeout(Duration::from_millis(100), crate::drain_usage(&meter, Duration::from_secs(10)))
            .await
            .unwrap();
    }

    #[test]
    fn flush_merges_duplicate_client_ids_across_shards_in_daily_and_month_files() {
        let t = Temp::new();
        let unix = 1_794_787_200; // 2026-11-16 00:00:00 UTC
        let day_str = day(unix);
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
        let ordinary = Identity::new("shared_id", Plan::internal());
        let managed = Identity::new("shared_id", Plan::internal()).with_managed(true);

        // Record activity for the same client ID in both shards on the same day.
        let (t1, l1) = meter.begin(&ordinary, "/v1/route", QueueKind::Routing, unix, Instant::now());
        drop(l1.ok().unwrap());
        t1.work(1, 100, 10);
        t1.answer(200, None);

        // Seed managed shard directly alongside ordinary shard to exercise flush merge
        // on both overlapping and distinct endpoints as well as closed monthly totals.
        {
            let mut m = meter.managed.lock().unwrap();
            let ep = m.days.get_mut(&day_str).unwrap().clients.entry(managed.id.clone()).or_default();
            let route = ep.entry("/v1/route".into()).or_default();
            route.requests = 2;
            route.admitted = 2;
            route.legs = 3;
            route.settled = 250;
            route.engine_ms = 25;
            route.answers.insert("200".into(), 2);
            let iso = ep.entry("/v1/reach".into()).or_default();
            iso.requests = 1;
            iso.admitted = 1;
            iso.answers.insert("200".into(), 1);
            m.dirty.insert(day_str.clone());
            m.month.closed.insert(managed.id.clone(), 5);
            m.month.dirty = true;
        }
        {
            let mut s = meter.state.lock().unwrap();
            s.month.closed.insert(ordinary.id.clone(), 4);
            s.month.dirty = true;
        }

        // Flush past midnight so both the merged day file and merged month file are written.
        meter.flush_at(unix + 86400 + 10).unwrap();

        let daily = Daily::read(&t.0, &day_str).unwrap();
        let route = &daily.clients["shared_id"]["/v1/route"];
        assert_eq!(route.requests, 3);
        assert_eq!(route.admitted, 3);
        assert_eq!(route.legs, 4);
        assert_eq!(route.settled, 350);
        assert_eq!(route.engine_ms, 35);
        assert_eq!(route.answers["200"], 3);
        assert_eq!(daily.clients["shared_id"]["/v1/reach"].admitted, 1);

        // Closed month total must sum both shards (4 + 5 from prior closed + 1 + 3 from day_str = 13).
        let month = MonthFile::read(&t.0, &day(unix + 86400)).expect("valid month file");
        assert_eq!(month.clients.get("shared_id"), Some(&13));
    }

    #[test]
    fn managed_migration_is_atomic_under_concurrent_first_requests() {
        let t = Temp::new();
        let unix = 1_794_787_200; // 2026-11-16 00:00:00 UTC
        let capped = Identity::new(
            "m_atomic",
            Plan {
                daily_requests: Some(2),
                ..Plan::internal()
            },
        )
        .with_managed(true);

        // Persist 2 admitted requests (exhausting the daily quota) and close the meter.
        {
            let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
            for _ in 0..2 {
                let (ticket, lease) = meter.begin(&capped, "/v1/route", QueueKind::Routing, unix, Instant::now());
                drop(lease.ok().unwrap());
                ticket.answer(200, None);
            }
            meter.flush_at(unix).unwrap();
        }

        // Reopen without managed_predicate: persisted counts start in `state` until migration.
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
        let state_guard = meter.state.lock().unwrap();
        let second_done = std::sync::atomic::AtomicBool::new(false);

        std::thread::scope(|scope| {
            let m1 = &meter;
            let id1 = &capped;
            let first = scope.spawn(move || m1.begin(id1, "/v1/route", QueueKind::Routing, unix, Instant::now()).1.is_ok());

            // Wait until `first` holds `migrating` and is blocked on `state_guard`.
            let start = Instant::now();
            while meter.migrating.try_lock().is_ok() {
                assert!(start.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                !meter.known_managed.lock().unwrap().contains_key("m_atomic"),
                "known_managed must not record id before migration finishes"
            );

            // A concurrent request for the same ID must wait on `migrating` rather than
            // observing an empty managed shard and bypassing the persisted daily cap.
            let m2 = &meter;
            let id2 = &capped;
            let second_done_ref = &second_done;
            let second = scope.spawn(move || {
                let admitted = m2.begin(id2, "/v1/route", QueueKind::Routing, unix, Instant::now()).1.is_ok();
                second_done_ref.store(true, Ordering::SeqCst);
                admitted
            });

            std::thread::sleep(Duration::from_millis(20));
            assert!(!second_done.load(Ordering::SeqCst), "second request must wait for migration");

            drop(state_guard);
            assert!(!first.join().unwrap(), "first request must see migrated daily quota");
            assert!(!second.join().unwrap(), "second request must see migrated daily quota");
        });

        assert!(meter.known_managed.lock().unwrap().contains_key("m_atomic"));
        assert!(!meter.state.lock().unwrap().days[&day(unix)].clients.contains_key("m_atomic"));
        assert_eq!(meter.managed.lock().unwrap().days[&day(unix)].clients["m_atomic"]["/v1/route"].admitted, 2);
    }

    #[test]
    fn relabel_moves_recorded_work_and_clears_empty_original_endpoint() {
        let t = Temp::new();
        let unix = 1_794_787_200;
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
        let who = client();

        // Simulate run_keyed + WorkRecord: work runs on a cloned Ticket before relabel.
        let (mut ticket, lease) = meter.begin(&who, "/v1/route", QueueKind::Routing, unix, Instant::now());
        let worker_ticket = ticket.clone();
        worker_ticket.work(2, 400, 15);
        worker_ticket.work(1, 100, 5);
        drop(lease.ok().unwrap());
        ticket.relabel("/v1/route:walk");
        // Late work recorded on the clone after relabel lands on the new label too.
        worker_ticket.work(1, 50, 3);
        ticket.answer(200, None);
        meter.flush_at(unix).unwrap();

        let daily = Daily::read(&t.0, &day(unix)).unwrap();
        let eps = &daily.clients["test"];
        assert!(!eps.contains_key("/v1/route"), "empty original endpoint must be removed");
        let walked = &eps["/v1/route:walk"];
        assert_eq!(walked.requests, 1);
        assert_eq!(walked.admitted, 1);
        assert_eq!(walked.legs, 4);
        assert_eq!(walked.settled, 550);
        assert_eq!(walked.engine_ms, 23);
        assert_eq!(walked.answers["200"], 1);

        // When another request remains on the original endpoint, relabel subtracts only
        // this ticket's counts and preserves the other request's counts intact.
        let (keep, keep_lease) = meter.begin(&who, "/v1/route", QueueKind::Routing, unix, Instant::now());
        keep.work(1, 75, 4);
        drop(keep_lease.ok().unwrap());
        keep.answer(200, None);

        let (mut moved, moved_lease) = meter.begin(&who, "/v1/route", QueueKind::Routing, unix, Instant::now());
        let moved_clone = moved.clone();
        moved_clone.work(3, 300, 12);
        drop(moved_lease.ok().unwrap());
        moved.relabel("/v1/route:car");
        moved.answer(200, None);
        meter.flush_at(unix).unwrap();

        let daily = Daily::read(&t.0, &day(unix)).unwrap();
        let kept = &daily.clients["test"]["/v1/route"];
        assert_eq!((kept.requests, kept.admitted, kept.legs, kept.settled, kept.engine_ms), (1, 1, 1, 75, 4));
        let car = &daily.clients["test"]["/v1/route:car"];
        assert_eq!((car.requests, car.admitted, car.legs, car.settled, car.engine_ms), (1, 1, 3, 300, 12));
    }

    #[test]
    fn charge_extra_quota_reserves_commits_and_spends_one_burst_token() {
        let t = Temp::new();
        let unix = 1_794_787_200; // 2026-11-16 00:00:00 UTC
        let at = Instant::now();
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();
        let who = Identity::new(
            "batch_ok",
            Plan {
                requests_per_second: Some(10),
                burst: Some(10),
                daily_requests: Some(100),
                monthly_requests: Some(1000),
                over_monthly: Some(OverMonthly::Refuse),
                concurrent: Some(4),
                internal: false,
                driving: false,
            },
        );

        // Batch of 50 (1 from begin + 49 extra) succeeds despite burst = 10.
        let (ticket, lease) = meter.begin(&who, "/v1/batch", QueueKind::Search, unix, at);
        let lease = lease.ok().expect("initial admission");
        let guard = ticket.charge_extra_quota(49).ok().expect("extra quota reserved");
        guard.commit();
        drop(lease);
        ticket.answer(200, None);

        meter.flush_at(unix).unwrap();
        let daily = Daily::read(&t.0, &day(unix)).unwrap();
        let c = &daily.clients["batch_ok"]["/v1/batch"];
        assert_eq!(c.admitted, 50);
        assert_eq!(c.requests, 50);
        assert_eq!(c.answers.get("200"), Some(&1));
        assert!(c.rejections.is_empty());

        // Only 1 burst token was spent (9 remain at the same instant).
        let (ticket2, lease2) = meter.begin(&who, "/v1/batch", QueueKind::Search, unix, at);
        let lease2 = lease2.ok().expect("second batch fits burst");
        let guard2 = ticket2.charge_extra_quota(49).ok().expect("exact daily cap of 100 succeeds");
        guard2.commit();
        drop(lease2);
        ticket2.answer(200, None);

        // Next request is now rejected by daily cap (100/100 used).
        let (_, over) = meter.begin(&who, "/v1/batch", QueueKind::Search, unix, at);
        assert_eq!(over.err().map(|l| l.code), Some("rate_limited"));

        meter.flush_at(unix).unwrap();
        let daily = Daily::read(&t.0, &day(unix)).unwrap();
        let c = &daily.clients["batch_ok"]["/v1/batch"];
        assert_eq!(c.admitted, 100);
        assert_eq!(c.requests, 101);
        assert_eq!(c.answers.get("200"), Some(&2));
    }

    #[test]
    fn charge_extra_quota_refuses_atomically_on_daily_and_monthly_caps() {
        let t = Temp::new();
        let unix = 1_794_787_200 + 3600; // 2026-11-16 01:00:00 UTC
        let at = Instant::now();
        let meter = Meter::open_at(Some(t.0.clone()), unix).unwrap();

        // Daily cap refusal: 20 used out of 60, batch of 50 (1 + 49) must refuse atomically.
        let daily_client = Identity::new(
            "daily_cap",
            Plan {
                requests_per_second: Some(10),
                burst: Some(10),
                daily_requests: Some(60),
                monthly_requests: Some(1000),
                over_monthly: Some(OverMonthly::Refuse),
                concurrent: Some(4),
                internal: false,
                driving: false,
            },
        );
        let (t1, l1) = meter.begin(&daily_client, "/v1/batch", QueueKind::Search, unix, at);
        let l1 = l1.ok().unwrap();
        t1.charge_extra_quota(19).ok().unwrap().commit();
        drop(l1);
        t1.answer(200, None);

        let (t2, l2) = meter.begin(&daily_client, "/v1/batch", QueueKind::Search, unix, at);
        let l2 = l2.ok().unwrap();
        let err = t2.charge_extra_quota(49).expect_err("20 + 50 > 60 must refuse");
        assert!(!err.pool_busy);
        assert_eq!(err.code, "rate_limited");
        assert_eq!(err.seconds, 86400 - unix % 86400);
        drop(l2);
        t2.answer(429, Some(err.code));

        meter.flush_at(unix).unwrap();
        let daily = Daily::read(&t.0, &day(unix)).unwrap();
        let c = &daily.clients["daily_cap"]["/v1/batch"];
        assert_eq!(c.admitted, 20);
        assert_eq!(c.requests, 21);
        assert_eq!(c.answers.get("200"), Some(&1));
        assert_eq!(c.answers.get("4xx:rate_limited"), Some(&1));
        assert_eq!(c.rejections.get("rate_limited"), Some(&1));
        assert!(!c.rejections.contains_key("pool_busy"));

        // Monthly cap refusal: 15 closed yesterday + 5 today = 20 used out of 60,
        // batch of 50 (1 + 49) refuses with monthly_limit and leaves counters intact.
        let prev_day = unix - 86400;
        let t_m = Temp::new();
        let meter_m = Meter::open_at(Some(t_m.0.clone()), prev_day).unwrap();
        let monthly_client = Identity::new(
            "monthly_cap",
            Plan {
                requests_per_second: Some(10),
                burst: Some(10),
                daily_requests: Some(100),
                monthly_requests: Some(60),
                over_monthly: Some(OverMonthly::Refuse),
                concurrent: Some(4),
                internal: false,
                driving: false,
            },
        );
        let (tp, lp) = meter_m.begin(&monthly_client, "/v1/batch", QueueKind::Search, prev_day, at);
        let lp = lp.ok().unwrap();
        tp.charge_extra_quota(14).ok().unwrap().commit();
        drop(lp);
        tp.answer(200, None);

        let (tc, lc) = meter_m.begin(&monthly_client, "/v1/batch", QueueKind::Search, unix, at);
        let lc = lc.ok().unwrap();
        tc.charge_extra_quota(4).ok().unwrap().commit();
        drop(lc);
        tc.answer(200, None);

        let (tr, lr) = meter_m.begin(&monthly_client, "/v1/batch", QueueKind::Search, unix, at);
        let lr = lr.ok().unwrap();
        let err = tr.charge_extra_quota(49).expect_err("20 + 50 > 60 must refuse monthly");
        assert!(!err.pool_busy);
        assert_eq!(err.code, "monthly_limit");
        assert_eq!(err.seconds, to_next_month(unix));
        drop(lr);
        tr.answer(429, Some(err.code));

        let state = meter_m.state.lock().unwrap();
        let c = &state.days[&day(unix)].clients["monthly_cap"]["/v1/batch"];
        assert_eq!(c.admitted, 5);
        assert_eq!(c.requests, 6);
        assert_eq!(c.answers.get("4xx:monthly_limit"), Some(&1));
        assert_eq!(c.rejections.get("monthly_limit"), Some(&1));
        assert!(!c.rejections.contains_key("pool_busy"));
        assert_eq!(state.month.closed.get("monthly_cap"), Some(&15));

        // Overflow safety: extra = u64::MAX must still refuse when cap = u64::MAX and used >= 1.
        let huge = Identity::new(
            "huge_cap",
            Plan {
                daily_requests: Some(u64::MAX),
                ..Plan::internal()
            },
        );
        let meter_h = Meter::open_at(None, unix).unwrap();
        let (th, lh) = meter_h.begin(&huge, "/v1/batch", QueueKind::Search, unix, at);
        let _lh = lh.ok().unwrap();
        assert_eq!(th.charge_extra_quota(u64::MAX).err().map(|l| l.code), Some("rate_limited"));
    }

    #[test]
    fn charge_extra_quota_drop_refunds_including_after_midnight_rollover() {
        let unix = 1_794_787_200 - 10; // 2026-11-15 23:59:50 UTC
        let next_day = 1_794_787_200 + 10; // 2026-11-16 00:00:10 UTC
        let at = Instant::now();
        let meter = Meter::open_at(None, unix).unwrap();
        let who = Identity::new(
            "midnight_batch",
            Plan {
                daily_requests: Some(100),
                monthly_requests: Some(100),
                over_monthly: Some(OverMonthly::Refuse),
                ..Plan::internal()
            },
        );

        // Request starts before midnight.
        let (ticket, lease) = meter.begin(&who, "/v1/batch", QueueKind::Search, unix, at);
        let _lease = lease.ok().unwrap();

        // Midnight rolls 2026-11-15 into month.closed (with Ticket 0's 1 admitted).
        meter.flush_at(next_day).unwrap();
        assert_eq!(meter.state.lock().unwrap().month.closed.get("midnight_batch"), Some(&1));

        // Reserve 49 extra on the closed day: both day file and month.closed advance by 49.
        let guard = ticket.charge_extra_quota(49).ok().expect("fits cap");
        {
            let state = meter.state.lock().unwrap();
            let c = &state.days[&day(unix)].clients["midnight_batch"]["/v1/batch"];
            assert_eq!((c.admitted, c.requests), (50, 50));
            assert_eq!(state.month.closed.get("midnight_batch"), Some(&50));
        }

        // Drop without commit: both day file and month.closed refund exact 49.
        drop(guard);
        {
            let state = meter.state.lock().unwrap();
            let c = &state.days[&day(unix)].clients["midnight_batch"]["/v1/batch"];
            assert_eq!((c.admitted, c.requests), (1, 1));
            assert_eq!(state.month.closed.get("midnight_batch"), Some(&1));
        }

        // Reserve again and commit: stays at 50 in both day and closed month.
        let guard = ticket.charge_extra_quota(49).ok().expect("fits cap after refund");
        guard.commit();
        let state = meter.state.lock().unwrap();
        let c = &state.days[&day(unix)].clients["midnight_batch"]["/v1/batch"];
        assert_eq!((c.admitted, c.requests), (50, 50));
        assert_eq!(state.month.closed.get("midnight_batch"), Some(&50));
    }

    #[test]
    fn charge_extra_quota_noop_for_zero_or_unadmitted_ticket() {
        let unix = 1_794_787_200;
        let at = Instant::now();
        let meter = Meter::open_at(None, unix).unwrap();
        let capped = Identity::new(
            "one_only",
            Plan {
                daily_requests: Some(1),
                ..Plan::internal()
            },
        );

        let (t1, l1) = meter.begin(&capped, "/v1/batch", QueueKind::Search, unix, at);
        let _l1 = l1.ok().unwrap();
        // extra == 0 is always a no-op even when at daily cap.
        let g = t1.charge_extra_quota(0).ok().expect("zero extra is no-op");
        drop(g);

        // Refused ticket (admitted = false) is also a no-op.
        let (t2, l2) = meter.begin(&capped, "/v1/batch", QueueKind::Search, unix, at);
        assert!(l2.is_err());
        let g2 = t2.charge_extra_quota(49).ok().expect("unadmitted ticket is no-op");
        drop(g2);

        let state = meter.state.lock().unwrap();
        let c = &state.days[&day(unix)].clients["one_only"]["/v1/batch"];
        assert_eq!((c.admitted, c.requests), (1, 2));
    }
}

#[cfg(test)]
mod month_tests;
