//! Aggregate counts only. Never receive request bodies or credentials here.
use crate::admission::QueueKind;
use crate::clients::{Identity, OverMonthly, Plan, atomic_write};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The account half's bound: at most this many account ids a day, twice
/// the accounts a portal list may hold (external key providers check it).
pub const MAX_PORTAL_DAILY_IDS: usize = 40_000;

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
pub fn day(seconds: u64) -> String {
    let time = seconds as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::gmtime_r(&time, &mut out);
    }
    format!("{:04}-{:02}-{:02}", out.tm_year + 1900, out.tm_mon + 1, out.tm_mday)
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
    let today = day(unix);
    let (y, m): (i64, i64) = (today[..4].parse().unwrap(), today[5..7].parse().unwrap());
    let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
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
/// The month the monthly limit counts (design notes 2.2): closed
/// days' admitted totals per client, beside `current`'s in `days`.
#[derive(Default)]
struct Month {
    /// The newest UTC day begun or flushed; `closed` is its month's days before it.
    current: String,
    closed: HashMap<String, u64>,
    /// Changed since the month file was written.
    dirty: bool,
}
struct State {
    portal: bool,
    portal_ids: Option<HashSet<String>>,
    dirty: HashSet<String>,
    days: BTreeMap<String, Daily>,
    month: Month,
    buckets: HashMap<String, Bucket>,
    /// Places' own buckets (#109), at the same plans' numbers: typing and
    /// map pans don't spend a key's routing rate. The daily count is shared.
    place_buckets: HashMap<String, Bucket>,
}
impl State {
    fn buckets_for(&mut self, places: bool) -> &mut HashMap<String, Bucket> {
        if places { &mut self.place_buckets } else { &mut self.buckets }
    }
    /// One admitted request more or less on `day`: a closed day of the month
    /// (a request begun before midnight, refunded after) moves its total too.
    fn admitted_changed(&mut self, day: &str, client: &str, more: bool) {
        let m = &mut self.month;
        if day < m.current.as_str() && same_month(day, &m.current) {
            let n = m.closed.entry(client.into()).or_default();
            *n = if more { n.saturating_add(1) } else { n.saturating_sub(1) };
            m.dirty = true;
        }
    }
}
/// The endpoint a response says it answered, when its body decided it (a
/// places search with `types`: `geocode::SEARCH_TYPES_LABEL`): usage counts
/// the request there instead of under its path (`Ticket::relabel`).
#[derive(Clone, Copy, Debug)]
pub struct Label(pub &'static str);
pub struct Meter {
    flushing: Mutex<()>,
    active: Arc<AtomicU64>,
    dir: Option<PathBuf>,
    state: Mutex<State>,
    portal: Mutex<State>,
    /// Requests whose month was looked up: only plans with a monthly rule.
    #[cfg(test)]
    pub(crate) month_lookups: AtomicU64,
}
#[derive(Clone)]
pub struct Ticket {
    meter: Arc<Meter>,
    day: String,
    client: String,
    endpoint: String,
    admitted: bool,
    rate_charge: Option<(u32, u32)>,
    tracked: bool,
    /// A places endpoint's: its bucket is the key's places bucket.
    places: bool,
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
    pub portal_busy: bool,
    /// The error's code: `rate_limited`, or `monthly_limit`.
    pub code: &'static str,
    pub message: &'static str,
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
        let mut ordinary = daily.clone();
        ordinary.clients.retain(|id, _| !id.starts_with("p_"));
        let mut portal = daily;
        portal.clients.retain(|id, _| id.starts_with("p_"));
        let (closed, dirty) = dir.as_ref().map_or_else(Default::default, |dir| MonthFile::load(dir, &today));
        let month = |portal: bool| Month {
            current: today.clone(),
            closed: closed
                .iter()
                .filter(|(id, _)| id.starts_with("p_") == portal)
                .map(|(id, n)| (id.clone(), *n))
                .collect(),
            dirty,
        };
        let (ordinary_month, portal_month) = (month(false), month(true));
        Ok(Arc::new(Self {
            flushing: Mutex::new(()),
            active: Arc::new(AtomicU64::new(0)),
            dir,
            state: Mutex::new(State {
                portal: false,
                portal_ids: None,
                dirty: HashSet::new(),
                days: BTreeMap::from([(today.clone(), ordinary)]),
                month: ordinary_month,
                buckets: HashMap::new(),
                place_buckets: HashMap::new(),
            }),
            portal: Mutex::new(State {
                portal: true,
                portal_ids: None,
                dirty: HashSet::new(),
                days: BTreeMap::from([(today, portal)]),
                month: portal_month,
                buckets: HashMap::new(),
                place_buckets: HashMap::new(),
            }),
            #[cfg(test)]
            month_lookups: AtomicU64::new(0),
        }))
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
    fn load_day(&self, state: &mut State, day: &str) {
        if !state.days.contains_key(day) {
            let daily = if let Some(dir) = &self.dir {
                Self::read_day(dir, day)
            } else {
                Daily::empty(day.into())
            };
            let mut daily = daily;
            daily.clients.retain(|id, _| id.starts_with("p_") == state.portal);
            state.days.insert(day.into(), daily);
        }
    }
    /// Moves the month on to `day`, closing the day it held: its admitted
    /// totals join the month's, or, in a new month, the month starts at zero.
    fn roll(&self, state: &mut State, day: &str) {
        if day <= state.month.current.as_str() {
            return;
        }
        let closing = std::mem::replace(&mut state.month.current, day.into());
        if same_month(&closing, day) {
            self.load_day(state, &closing);
            let State { days, month, .. } = state;
            for (id, endpoints) in &days[&closing].clients {
                let n = admitted(endpoints);
                if n > 0 {
                    let total = month.closed.entry(id.clone()).or_default();
                    *total = total.saturating_add(n);
                }
            }
        } else {
            state.month.closed.clear();
        }
        state.month.dirty = true;
    }
    fn state_for(&self, id: &str) -> &Mutex<State> {
        if id.starts_with("p_") { &self.portal } else { &self.state }
    }
    pub fn retain_portal_ids(&self, ids: HashSet<String>) {
        let mut state = self.portal.lock().unwrap_or_else(PoisonError::into_inner);
        state.buckets.retain(|id, bucket| ids.contains(id) || bucket.active.load(Ordering::Relaxed) > 0);
        state
            .place_buckets
            .retain(|id, bucket| ids.contains(id) || bucket.active.load(Ordering::Relaxed) > 0);
        // Also prevents an identity resolved just before a reload from recreating
        // a removed bucket after that reload. Keep busy buckets so a restored
        // account shares the count until all its in-flight leases finish.
        state.portal_ids = Some(ids);
    }
    #[doc(hidden)]
    pub fn begin(self: &Arc<Self>, identity: &Identity, endpoint: &str, kind: QueueKind, unix: u64, at: Instant) -> (Ticket, Result<Arc<Lease>, Limited>) {
        let day = day(unix);
        let mut state = self.state_for(&identity.id).lock().unwrap_or_else(PoisonError::into_inner);
        self.load_day(&mut state, &day);
        self.roll(&mut state, &day);
        if Self::past_bound(&state, &day, &identity.id) {
            // No bucket, counter or tracked ticket for identities past the bound.
            return (
                Ticket {
                    meter: self.clone(),
                    day,
                    client: identity.id.clone(),
                    endpoint: endpoint.into(),
                    admitted: false,
                    rate_charge: None,
                    tracked: false,
                    places: kind == QueueKind::Search,
                },
                Err(Limited {
                    seconds: 1,
                    portal_busy: true,
                    code: "rate_limited",
                    message: "Free keys are busy right now. Try again in a second.",
                }),
            );
        }
        let daily_requests = state.days[&day].clients.get(&identity.id).map_or(0, admitted);
        let p = &identity.plan;
        // Only a tier that refuses past its monthly limit looks at the month:
        // closed days plus the current one's (2.2).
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
        let places = kind == QueueKind::Search;
        let b = state.buckets_for(places).entry(identity.id.clone()).or_insert_with(|| Bucket::new(p, at));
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
        // The month before the day: its reset is the later one (2.3).
        let limit = if monthly.is_some_and(|(used, cap)| used >= cap) {
            Some(Limited {
                portal_busy: false,
                seconds: to_next_month(unix),
                code: "monthly_limit",
                message: "You've reached this month's request limit. It resets on the 1st at 00:00 UTC.",
            })
        } else if p.daily_requests.is_some_and(|cap| daily_requests >= cap) {
            Some(Limited {
                portal_busy: false,
                seconds: 86400 - unix % 86400,
                code: "rate_limited",
                message: "You've reached today's request limit. Try again after midnight UTC.",
            })
        } else if p.concurrent.is_some_and(|cap| b.active.load(Ordering::Relaxed) >= cap) {
            Some(Limited {
                portal_busy: false,
                seconds: 1,
                code: "rate_limited",
                message: "You have too many requests running. Try again in a second.",
            })
        } else if let Some(rate) = p.requests_per_second
            && b.tokens < 1.0
        {
            Some(Limited {
                portal_busy: false,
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
            endpoint: endpoint.into(),
            admitted: permit.is_ok(),
            rate_charge: p.requests_per_second.zip(p.burst),
            tracked: true,
            places,
        };
        let count = ticket.counts(&mut state);
        count.requests = count.requests.saturating_add(1);
        if ticket.admitted {
            count.admitted = count.admitted.saturating_add(1);
            state.admitted_changed(&ticket.day, &ticket.client, true);
        }
        (ticket, permit)
    }
    /// A portal identity this meter keeps no count for: past the day's
    /// bound on portal ids, or no longer on the portal's list.
    fn past_bound(state: &State, day: &str, id: &str) -> bool {
        state.portal
            && ((!state.days[day].clients.contains_key(id) && state.days[day].clients.len() >= MAX_PORTAL_DAILY_IDS)
                || state.portal_ids.as_ref().is_some_and(|ids| !ids.contains(id)))
    }
    /// A request refused before `begin` (an endpoint gate, `code`
    /// `not_in_plan`): counted as a request, its 403 answer and the
    /// rejection, never admitted, so it spends no daily or monthly count,
    /// no rate token and no concurrency.
    pub(crate) fn refused(self: &Arc<Self>, identity: &Identity, endpoint: &str, kind: QueueKind, unix: u64, code: &'static str) {
        let day = day(unix);
        let mut state = self.state_for(&identity.id).lock().unwrap_or_else(PoisonError::into_inner);
        self.load_day(&mut state, &day);
        self.roll(&mut state, &day);
        if Self::past_bound(&state, &day, &identity.id) {
            return;
        }
        let ticket = Ticket {
            meter: self.clone(),
            day,
            client: identity.id.clone(),
            endpoint: endpoint.into(),
            admitted: false,
            rate_charge: None,
            tracked: true,
            places: kind == QueueKind::Search,
        };
        let c = ticket.counts(&mut state);
        c.requests = c.requests.saturating_add(1);
        drop(state);
        ticket.answer(403, Some(code));
    }
    pub(crate) fn unauthenticated(self: &Arc<Self>) {
        let ticket = Ticket {
            meter: self.clone(),
            day: today(),
            client: "_unauthenticated".into(),
            endpoint: "all".into(),
            admitted: false,
            rate_charge: None,
            tracked: true,
            places: false,
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.load_day(&mut state, &ticket.day);
        let c = ticket.counts(&mut state);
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
        let Some(dir) = &self.dir else {
            let yesterday = day(unix.saturating_sub(86400));
            for lock in [&self.state, &self.portal] {
                let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                // The month's current day is never older than yesterday, so never evicted.
                self.roll(&mut state, &day(unix));
                state.days.retain(|day, _| day >= &yesterday);
                state.dirty.retain(|day| day >= &yesterday);
            }
            return Ok(());
        };
        // Serialize flushes; snapshot each counter map separately before writing.
        let _flushing = self.flushing.lock().unwrap_or_else(PoisonError::into_inner);
        // Portal cloning never takes the lock used by ordinary clients.
        // A day closes at the first flush after midnight, whether or not a
        // request has come since.
        let mut dirty = HashSet::new();
        let mut month_dirty = false;
        for lock in [&self.state, &self.portal] {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            self.roll(&mut state, &day(unix));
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
        for lock in [&self.state, &self.portal] {
            let (portal, missing) = {
                let state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                (
                    state.portal,
                    dirty.iter().filter(|day| !state.days.contains_key(*day)).cloned().collect::<Vec<_>>(),
                )
            };
            let mut days = BTreeMap::new();
            for day in missing {
                let mut daily = Daily::read(dir, &day)?;
                daily.clients.retain(|id, _| id.starts_with("p_") == portal);
                days.insert(day, daily);
            }
            recovered.push(days);
        }
        let mut snapshots = BTreeMap::<String, Daily>::new();
        // Each half's month, taken with its days so the two agree.
        let mut months = Vec::new();
        for (lock, recovered) in [&self.state, &self.portal].into_iter().zip(recovered) {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            for (day, daily) in recovered {
                state.days.entry(day).or_insert(daily);
            }
            snapshotting(state.portal);
            if month_dirty {
                months.push((state.month.current.clone(), state.month.closed.clone()));
                state.month.dirty = false;
            }
            for day in &dirty {
                snapshots
                    .entry(day.clone())
                    .or_insert_with(|| Daily::empty(day.clone()))
                    .clients
                    .extend(state.days[day].clients.clone());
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
                for lock in [&self.state, &self.portal] {
                    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    state.dirty.extend(dirty.iter().cloned());
                    state.month.dirty |= month_dirty;
                }
                return Err(error);
            }
        }
        // After the day files: it records them as they now are.
        if let [(current, ordinary), (portal_current, portal)] = &months[..] {
            let result = if current == portal_current {
                MonthFile::write(dir, current, ordinary.iter().chain(portal).map(|(id, n)| (id.clone(), *n)).collect())
            } else {
                // A request rolled one half past midnight between the snapshots: next time.
                Ok(())
            };
            if current != portal_current || result.is_err() {
                for lock in [&self.state, &self.portal] {
                    lock.lock().unwrap_or_else(PoisonError::into_inner).month.dirty = true;
                }
            }
            result?;
        }
        let yesterday = day(unix.saturating_sub(86400));
        for lock in [&self.state, &self.portal] {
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
    pub fn bucket_ids(&self, portal: bool) -> HashSet<String> {
        let lock = if portal { &self.portal } else { &self.state };
        lock.lock().unwrap_or_else(PoisonError::into_inner).buckets.keys().cloned().collect()
    }
    pub fn persistent(&self) -> bool {
        self.dir.is_some()
    }
}
impl Ticket {
    fn counts<'a>(&self, state: &'a mut State) -> &'a mut Counts {
        // An old in-flight request can finish after its clean day was evicted.
        // Reload its persisted totals before recording the late work/answer.
        self.meter.load_day(state, &self.day);
        state.dirty.insert(self.day.clone());
        state
            .days
            .get_mut(&self.day)
            .unwrap()
            .clients
            .entry(self.client.clone())
            .or_default()
            .entry(self.endpoint.clone())
            .or_default()
    }
    pub fn answer(&self, status: u16, code: Option<&str>) {
        if !self.tracked {
            return;
        }
        let mut state = self.meter.state_for(&self.client).lock().unwrap_or_else(PoisonError::into_inner);
        let c = self.counts(&mut state);
        // A request gate's or a size gate's refusal gives the count back as a 429 does.
        let gated = status == 403 && matches!(code, Some("not_in_plan" | "plan_limit"));
        if self.admitted && (status == 429 || (status == 503 && code == Some("busy")) || gated) {
            c.admitted = c.admitted.saturating_sub(1);
            state.admitted_changed(&self.day, &self.client, false);
        }
        if self.admitted
            && status == 429
            && code == Some("portal_busy")
            && let Some((rate, burst)) = self.rate_charge
            && let Some(bucket) = state.buckets_for(self.places).get_mut(&self.client)
            && bucket.rate == Some(rate)
            && bucket.burst == Some(burst)
        {
            bucket.tokens = (bucket.tokens + 1.0).min(f64::from(burst));
        }
        let c = self.counts(&mut state);
        let key = if status >= 500 {
            "5xx".into()
        } else if status >= 400 {
            format!(
                "4xx:{}",
                if code == Some("portal_busy") {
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
            reason
            @ ("rate_limited" | "monthly_limit" | "not_in_plan" | "plan_limit" | "origin_not_allowed" | "busy" | "portal_busy" | "auth" | "unauthorized"),
        ) = code
        {
            // The ledger keeps its own name for a refused key (1.0.0 renamed the code).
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
        if !self.tracked || self.endpoint == endpoint {
            self.endpoint = endpoint.into();
            return;
        }
        let mut state = self.meter.state_for(&self.client).lock().unwrap_or_else(PoisonError::into_inner);
        let c = self.counts(&mut state);
        c.requests = c.requests.saturating_sub(1);
        if self.admitted {
            c.admitted = c.admitted.saturating_sub(1);
        }
        let empty = c.requests == 0 && c.admitted == 0 && c.answers.is_empty() && c.rejections.is_empty() && c.legs == 0 && c.settled == 0 && c.engine_ms == 0;
        if empty && let Some(endpoints) = state.days.get_mut(&self.day).and_then(|d| d.clients.get_mut(&self.client)) {
            endpoints.remove(&self.endpoint);
        }
        self.endpoint = endpoint.into();
        let c = self.counts(&mut state);
        c.requests = c.requests.saturating_add(1);
        if self.admitted {
            c.admitted = c.admitted.saturating_add(1);
        }
    }
    pub fn work(&self, legs: u64, settled: u64, ms: u64) {
        if !self.tracked {
            return;
        }
        let mut state = self.meter.state_for(&self.client).lock().unwrap_or_else(PoisonError::into_inner);
        let c = self.counts(&mut state);
        c.legs = c.legs.saturating_add(legs);
        c.settled = c.settled.saturating_add(settled);
        c.engine_ms = c.engine_ms.saturating_add(ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_tests::Temp;
    use std::panic::{AssertUnwindSafe, catch_unwind};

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
    fn portal_lock_and_flush_do_not_block_ordinary_accounting() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let t = Temp::new();
        let meter = Meter::open(Some(t.0.clone())).unwrap();
        let ordinary = client();
        let portal = Identity::new("p_0123456789abcdef", Plan::internal());
        let (ticket, lease) = meter.begin(&portal, "route", crate::admission::QueueKind::Routing, now(), Instant::now());
        drop(lease);
        ticket.work(1, 2, 3);
        std::thread::scope(|scope| {
            // Pause the real flush while it holds the portal snapshot lock.
            let (started_tx, started_rx) = channel();
            let (release_tx, release_rx) = channel();
            let meter_ref = &meter;
            let flushing = scope.spawn(move || {
                meter_ref
                    .flush_with(now(), |portal| {
                        if portal {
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
            result.expect("portal accounting or flush blocked a client");
            flushing.join().unwrap();
        });
        meter.flush().unwrap();
        let daily = Daily::read(&t.0, &today()).unwrap();
        assert_eq!(daily.clients["test"]["route"].settled, 5);
        assert_eq!(daily.clients[&portal.id]["route"].settled, 2);
        // Recovery and a late update must preserve both halves of an evicted day.
        let tomorrow = now() + 3 * 86400;
        meter.flush_at(tomorrow).unwrap();
        assert!(meter.state.lock().unwrap().days.is_empty());
        assert!(meter.portal.lock().unwrap().days.is_empty());
        ticket.work(1, 11, 13);
        meter.flush_at(tomorrow).unwrap();
        let recovered = Meter::open(Some(t.0.clone())).unwrap();
        let daily = Daily::read(&t.0, &today()).unwrap();
        assert_eq!(daily.clients["test"]["route"].settled, 5);
        assert_eq!(daily.clients[&portal.id]["route"].settled, 13);
        let (ticket, lease) = recovered.begin(&portal, "route", crate::admission::QueueKind::Routing, now(), Instant::now());
        drop(lease);
        ticket.answer(200, None);
        recovered.flush().unwrap();
        let daily = Daily::read(&t.0, &today()).unwrap();
        assert_eq!(daily.clients["test"]["route"].settled, 5);
        assert_eq!(daily.clients[&portal.id]["route"].requests, 2);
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
        let portal = Identity::new("p_0123456789abcdef", Plan::internal());
        let mut old = Vec::new();
        for offset in 0..4 {
            for identity in [&client(), &portal] {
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
        for lock in [&meter.state, &meter.portal] {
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
        for lock in [&meter.state, &meter.portal] {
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
}

#[cfg(test)]
mod month_tests;
