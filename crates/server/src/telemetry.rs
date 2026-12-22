//! Lock-free runtime telemetry for major page faults (`RUSAGE_THREAD`) and
//! Turn-Table CCH dispatch outcomes.
//!
//! All counters use `Relaxed` atomics with zero locks on the request hot path.
//! On Linux, `thread_rusage` reads `getrusage(RUSAGE_THREAD)` before and after
//! each request's blocking worker closure, measuring exact faults on the
//! primary worker thread (single-leg climbs, unpacking, and most searches).
//! Faults incurred on borrowed helper threads (`App::join` or parallel matrix
//! workers) are not included in the primary thread's count. On non-Linux
//! platforms, `THREAD_RUSAGE_SUPPORTED` is `false` and page-fault deltas are
//! reported as `None` rather than racing on process-wide `RUSAGE_SELF`.

use serde::Serialize;
use sidewinder_core::hierarchy::turn_table::Outcome;
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

/// Whether per-thread `getrusage(RUSAGE_THREAD)` is supported on this target.
#[cfg(target_os = "linux")]
pub(crate) const THREAD_RUSAGE_SUPPORTED: bool = true;

/// Whether per-thread `getrusage(RUSAGE_THREAD)` is supported on this target.
#[cfg(not(target_os = "linux"))]
pub(crate) const THREAD_RUSAGE_SUPPORTED: bool = false;

/// Snapshot of one thread's cumulative page-fault counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadFaults {
    pub(crate) majflt: u64,
    pub(crate) minflt: u64,
}

/// Reads the calling thread's cumulative major and minor page faults on Linux.
#[cfg(target_os = "linux")]
pub(crate) fn thread_rusage() -> Option<ThreadFaults> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` writes only to the valid mutable pointer `usage`
    // and retains no reference after returning.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `rc == 0` guarantees `usage` was initialized by `getrusage`.
    let usage = unsafe { usage.assume_init() };
    Some(ThreadFaults {
        majflt: u64::try_from(usage.ru_majflt).unwrap_or(0),
        minflt: u64::try_from(usage.ru_minflt).unwrap_or(0),
    })
}

/// Per-thread `getrusage(RUSAGE_THREAD)` is unavailable on non-Linux targets.
#[cfg(not(target_os = "linux"))]
pub(crate) fn thread_rusage() -> Option<ThreadFaults> {
    None
}

/// Computes a saturating delta between two snapshots of the same thread.
pub(crate) fn fault_delta(before: Option<ThreadFaults>, after: Option<ThreadFaults>) -> Option<ThreadFaults> {
    let (b, a) = (before?, after?);
    Some(ThreadFaults {
        majflt: a.majflt.saturating_sub(b.majflt),
        minflt: a.minflt.saturating_sub(b.minflt),
    })
}

/// Maps a per-request major page-fault count to its fixed histogram bucket:
/// `0`, `1-10`, `11-100`, `101-1000`, `>1000`.
pub(crate) fn bucket_index(majflt: u64) -> usize {
    match majflt {
        0 => 0,
        1..=10 => 1,
        11..=100 => 2,
        101..=1000 => 3,
        _ => 4,
    }
}

/// Stable short label for a Turn-Table CCH `Outcome` in structured logs.
pub(crate) fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Used => "used",
        Outcome::ViaBanFallback => "via_ban_fallback",
        Outcome::Ineligible => "ineligible",
        Outcome::NoPublicRoute => "no_public_route",
        Outcome::UnpackFallback => "unpack_fallback",
    }
}

/// Priority used to retain the most diagnostic outcome seen during a request
/// so retries or later legs never mask a fallback in the request log line.
fn outcome_rank(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::Ineligible => 0,
        Outcome::Used => 1,
        Outcome::NoPublicRoute => 2,
        Outcome::UnpackFallback => 3,
        Outcome::ViaBanFallback => 4,
    }
}

thread_local! {
    /// `None` outside an active admitted request; `Some(None)` while active
    /// with no Turn-Table outcome yet; `Some(Some(outcome))` once recorded.
    static REQUEST_TT: Cell<Option<Option<Outcome>>> = const { Cell::new(None) };
}

/// Activates the calling worker thread's per-request Turn-Table outcome slot.
pub(crate) fn enter_request_tt() {
    REQUEST_TT.with(|cell| cell.set(Some(None)));
}

/// Clears and deactivates the calling worker thread's per-request Turn-Table slot.
pub(crate) fn exit_request_tt() {
    REQUEST_TT.with(|cell| cell.set(None));
}

/// Records an outcome into the calling worker thread's active request log slot,
/// keeping the highest-priority outcome seen during the request. Calls outside
/// an active admitted request scope are ignored so TLS stays clean.
fn record_request_tt(outcome: Outcome) {
    REQUEST_TT.with(|cell| {
        let Some(current) = cell.get() else {
            return;
        };
        let replace = match current {
            None => true,
            Some(prev) => outcome_rank(outcome) > outcome_rank(prev),
        };
        if replace {
            cell.set(Some(Some(outcome)));
        }
    });
}

/// Takes the recorded outcome (if any) and deactivates the calling worker
/// thread's per-request Turn-Table outcome slot.
pub(crate) fn take_request_tt() -> Option<Outcome> {
    REQUEST_TT.with(|cell| cell.replace(None)).flatten()
}

/// Per-request telemetry captured on the blocking worker thread for logging.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RequestTelemetry {
    pub(crate) faults: Option<ThreadFaults>,
    pub(crate) tt: Option<Outcome>,
}

impl RequestTelemetry {
    /// Formats optional ` majflt=N` and ` tt=<outcome>` log fields.
    pub(crate) fn log_suffix(self) -> String {
        let mut out = String::new();
        if let Some(f) = self.faults {
            use std::fmt::Write;
            let _ = write!(out, " majflt={}", f.majflt);
        }
        if let Some(tt) = self.tt {
            out.push_str(" tt=");
            out.push_str(outcome_label(tt));
        }
        out
    }
}

#[derive(Default)]
struct FaultCounters {
    requests: AtomicU64,
    warm_requests: AtomicU64,
    warm_us_total: AtomicU64,
    cold_requests: AtomicU64,
    cold_us_total: AtomicU64,
    majflt_total: AtomicU64,
    majflt_max: AtomicU64,
    minflt_total: AtomicU64,
    buckets: [AtomicU64; 5],
}

#[derive(Default)]
struct OutcomeCounters {
    used: AtomicU64,
    via_ban_fallback: AtomicU64,
    ineligible: AtomicU64,
    no_public_route: AtomicU64,
    unpack_fallback: AtomicU64,
}

impl OutcomeCounters {
    fn record(&self, outcome: Outcome) {
        let counter = match outcome {
            Outcome::Used => &self.used,
            Outcome::ViaBanFallback => &self.via_ban_fallback,
            Outcome::Ineligible => &self.ineligible,
            Outcome::NoPublicRoute => &self.no_public_route,
            Outcome::UnpackFallback => &self.unpack_fallback,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot {
            used: self.used.load(Ordering::Relaxed),
            via_ban_fallback: self.via_ban_fallback.load(Ordering::Relaxed),
            ineligible: self.ineligible.load(Ordering::Relaxed),
            no_public_route: self.no_public_route.load(Ordering::Relaxed),
            unpack_fallback: self.unpack_fallback.load(Ordering::Relaxed),
        }
    }
}

#[derive(Default)]
struct ModeOutcomeCounters {
    bike: OutcomeCounters,
    walk: OutcomeCounters,
    car: OutcomeCounters,
}

impl ModeOutcomeCounters {
    fn record(&self, mode: &str, outcome: Outcome) {
        let counters = match mode {
            "walk" | "foot" => &self.walk,
            "car" => &self.car,
            _ => &self.bike,
        };
        counters.record(outcome);
    }

    fn snapshot(&self) -> TurnTableSnapshot {
        TurnTableSnapshot {
            bike: self.bike.snapshot(),
            walk: self.walk.snapshot(),
            car: self.car.snapshot(),
        }
    }
}

/// Process-wide lock-free telemetry owned by `App` and shared with each `Map`.
#[derive(Default)]
pub(crate) struct Telemetry {
    faults: FaultCounters,
    tt_route: ModeOutcomeCounters,
    tt_matrix: ModeOutcomeCounters,
}

impl Telemetry {
    /// Records a completed blocking request's elapsed microseconds and optional
    /// per-thread page-fault delta.
    pub(crate) fn record_request(&self, duration_us: u64, faults: Option<ThreadFaults>) {
        let Some(f) = faults else {
            return;
        };
        self.faults.requests.fetch_add(1, Ordering::Relaxed);
        if f.majflt == 0 {
            self.faults.warm_requests.fetch_add(1, Ordering::Relaxed);
            self.faults.warm_us_total.fetch_add(duration_us, Ordering::Relaxed);
        } else {
            self.faults.cold_requests.fetch_add(1, Ordering::Relaxed);
            self.faults.cold_us_total.fetch_add(duration_us, Ordering::Relaxed);
            self.faults.majflt_total.fetch_add(f.majflt, Ordering::Relaxed);
            self.faults.majflt_max.fetch_max(f.majflt, Ordering::Relaxed);
        }
        self.faults.minflt_total.fetch_add(f.minflt, Ordering::Relaxed);
        self.faults.buckets[bucket_index(f.majflt)].fetch_add(1, Ordering::Relaxed);
    }

    /// Records a single-leg/route Turn-Table CCH dispatch outcome for `mode`
    /// (`"bike"`, `"walk"`, or `"car"`) and updates the active request log slot.
    pub(crate) fn record_turn_table(&self, mode: &str, outcome: Outcome) {
        self.tt_route.record(mode, outcome);
        record_request_tt(outcome);
    }

    /// Records a matrix-cell Turn-Table CCH outcome for `mode` (`"bike"`,
    /// `"walk"`, or `"car"`) separately from single-leg route counters, and
    /// updates the active request log slot.
    pub(crate) fn record_matrix_turn_table(&self, mode: &str, outcome: Outcome) {
        self.tt_matrix.record(mode, outcome);
        record_request_tt(outcome);
    }

    /// Returns a point-in-time snapshot serialized into internal `/v1/health`.
    pub(crate) fn snapshot(&self) -> Snapshot {
        Snapshot {
            thread_rusage_supported: THREAD_RUSAGE_SUPPORTED,
            page_faults: FaultSnapshot {
                requests: self.faults.requests.load(Ordering::Relaxed),
                warm_requests: self.faults.warm_requests.load(Ordering::Relaxed),
                warm_us_total: self.faults.warm_us_total.load(Ordering::Relaxed),
                cold_requests: self.faults.cold_requests.load(Ordering::Relaxed),
                cold_us_total: self.faults.cold_us_total.load(Ordering::Relaxed),
                majflt_total: self.faults.majflt_total.load(Ordering::Relaxed),
                majflt_max: self.faults.majflt_max.load(Ordering::Relaxed),
                minflt_total: self.faults.minflt_total.load(Ordering::Relaxed),
                buckets: BucketSnapshot {
                    zero: self.faults.buckets[0].load(Ordering::Relaxed),
                    b1_10: self.faults.buckets[1].load(Ordering::Relaxed),
                    b11_100: self.faults.buckets[2].load(Ordering::Relaxed),
                    b101_1000: self.faults.buckets[3].load(Ordering::Relaxed),
                    gt_1000: self.faults.buckets[4].load(Ordering::Relaxed),
                },
            },
            turn_table: self.tt_route.snapshot(),
            matrix_turn_table: self.tt_matrix.snapshot(),
        }
    }

    pub(crate) fn to_json_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&self.snapshot()).expect("telemetry json")
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    pub(crate) thread_rusage_supported: bool,
    pub(crate) page_faults: FaultSnapshot,
    pub(crate) turn_table: TurnTableSnapshot,
    pub(crate) matrix_turn_table: TurnTableSnapshot,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FaultSnapshot {
    pub(crate) requests: u64,
    pub(crate) warm_requests: u64,
    pub(crate) warm_us_total: u64,
    pub(crate) cold_requests: u64,
    pub(crate) cold_us_total: u64,
    pub(crate) majflt_total: u64,
    pub(crate) majflt_max: u64,
    pub(crate) minflt_total: u64,
    pub(crate) buckets: BucketSnapshot,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct BucketSnapshot {
    #[serde(rename = "0")]
    pub(crate) zero: u64,
    #[serde(rename = "1-10")]
    pub(crate) b1_10: u64,
    #[serde(rename = "11-100")]
    pub(crate) b11_100: u64,
    #[serde(rename = "101-1000")]
    pub(crate) b101_1000: u64,
    #[serde(rename = ">1000")]
    pub(crate) gt_1000: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct TurnTableSnapshot {
    pub(crate) bike: OutcomeSnapshot,
    pub(crate) walk: OutcomeSnapshot,
    pub(crate) car: OutcomeSnapshot,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutcomeSnapshot {
    pub(crate) used: u64,
    pub(crate) via_ban_fallback: u64,
    pub(crate) ineligible: u64,
    pub(crate) no_public_route: u64,
    pub(crate) unpack_fallback: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn fault_delta_handles_missing_and_saturates_backwards() {
        assert_eq!(fault_delta(None, Some(ThreadFaults { majflt: 5, minflt: 10 })), None);
        assert_eq!(fault_delta(Some(ThreadFaults { majflt: 5, minflt: 10 }), None), None);
        assert_eq!(fault_delta(None, None), None);
        assert_eq!(
            fault_delta(
                Some(ThreadFaults { majflt: 3, minflt: 20 }),
                Some(ThreadFaults { majflt: 8, minflt: 35 })
            ),
            Some(ThreadFaults { majflt: 5, minflt: 15 })
        );
        // Backwards / wrapped counters saturate cleanly to zero.
        assert_eq!(
            fault_delta(
                Some(ThreadFaults { majflt: 10, minflt: 50 }),
                Some(ThreadFaults { majflt: 4, minflt: 12 })
            ),
            Some(ThreadFaults { majflt: 0, minflt: 0 })
        );
    }

    #[test]
    fn bucket_classification_covers_all_boundaries() {
        for (majflt, want) in [
            (0, 0),
            (1, 1),
            (10, 1),
            (11, 2),
            (100, 2),
            (101, 3),
            (1000, 3),
            (1001, 4),
            (u64::MAX, 4),
        ] {
            assert_eq!(bucket_index(majflt), want, "majflt={majflt}");
        }
    }

    #[test]
    fn page_fault_counters_track_warm_cold_max_and_buckets() {
        let t = Telemetry::default();
        t.record_request(1500, None);
        assert_eq!(t.snapshot().page_faults.requests, 0);

        t.record_request(1200, Some(ThreadFaults { majflt: 0, minflt: 3 }));
        t.record_request(800, Some(ThreadFaults { majflt: 0, minflt: 1 }));
        t.record_request(9500, Some(ThreadFaults { majflt: 5, minflt: 40 }));
        t.record_request(4200, Some(ThreadFaults { majflt: 10, minflt: 12 }));
        t.record_request(18000, Some(ThreadFaults { majflt: 100, minflt: 200 }));
        t.record_request(33000, Some(ThreadFaults { majflt: 1000, minflt: 300 }));
        t.record_request(50000, Some(ThreadFaults { majflt: 2500, minflt: 900 }));
        // Smaller fault count afterwards must not reduce `majflt_max`.
        t.record_request(6000, Some(ThreadFaults { majflt: 2, minflt: 4 }));

        let pf = t.snapshot().page_faults;
        assert_eq!(pf.requests, 8);
        assert_eq!(pf.warm_requests, 2);
        assert_eq!(pf.warm_us_total, 2000);
        assert_eq!(pf.cold_requests, 6);
        assert_eq!(pf.cold_us_total, 120700);
        assert_eq!(pf.majflt_total, 3617);
        assert_eq!(pf.majflt_max, 2500);
        assert_eq!(pf.minflt_total, 1460);
        assert_eq!(
            pf.buckets,
            BucketSnapshot {
                zero: 2,
                b1_10: 3,
                b11_100: 1,
                b101_1000: 1,
                gt_1000: 1,
            }
        );
    }

    #[test]
    fn turn_table_counters_and_request_log_priority() {
        let t = Telemetry::default();
        // Outside an active admitted request scope, TLS must stay untouched.
        exit_request_tt();
        t.record_turn_table("bike", Outcome::ViaBanFallback);
        assert_eq!(take_request_tt(), None);

        enter_request_tt();
        // No stale outcome leaked from the earlier unscoped call.
        assert_eq!(take_request_tt(), None);

        enter_request_tt();
        t.record_turn_table("bike", Outcome::Ineligible);
        assert_eq!(take_request_tt(), Some(Outcome::Ineligible));
        assert_eq!(take_request_tt(), None);

        enter_request_tt();
        t.record_turn_table("bike", Outcome::Used);
        t.record_turn_table("bike", Outcome::ViaBanFallback);
        // Subsequent retries or legs must not mask the fallback.
        t.record_turn_table("bike", Outcome::Used);
        t.record_turn_table("bike", Outcome::Ineligible);
        assert_eq!(take_request_tt(), Some(Outcome::ViaBanFallback));

        enter_request_tt();
        t.record_turn_table("walk", Outcome::UnpackFallback);
        t.record_matrix_turn_table("car", Outcome::NoPublicRoute);
        assert_eq!(take_request_tt(), Some(Outcome::UnpackFallback));

        let snap = t.snapshot();
        assert_eq!(
            snap.turn_table.bike,
            OutcomeSnapshot {
                used: 2,
                via_ban_fallback: 2,
                ineligible: 2,
                no_public_route: 0,
                unpack_fallback: 0,
            }
        );
        assert_eq!(
            snap.turn_table.walk,
            OutcomeSnapshot {
                used: 0,
                via_ban_fallback: 0,
                ineligible: 0,
                no_public_route: 0,
                unpack_fallback: 1,
            }
        );
        assert_eq!(
            snap.turn_table.car,
            OutcomeSnapshot {
                used: 0,
                via_ban_fallback: 0,
                ineligible: 0,
                no_public_route: 0,
                unpack_fallback: 0,
            }
        );
        assert_eq!(
            snap.matrix_turn_table.car,
            OutcomeSnapshot {
                used: 0,
                via_ban_fallback: 0,
                ineligible: 0,
                no_public_route: 1,
                unpack_fallback: 0,
            }
        );
        assert_eq!(snap.matrix_turn_table.bike.used, 0);
    }

    #[test]
    fn log_suffix_and_json_schema() {
        assert_eq!(RequestTelemetry::default().log_suffix(), "");
        assert_eq!(
            RequestTelemetry {
                faults: Some(ThreadFaults { majflt: 0, minflt: 5 }),
                tt: None,
            }
            .log_suffix(),
            " majflt=0"
        );
        assert_eq!(
            RequestTelemetry {
                faults: Some(ThreadFaults { majflt: 42, minflt: 5 }),
                tt: Some(Outcome::ViaBanFallback),
            }
            .log_suffix(),
            " majflt=42 tt=via_ban_fallback"
        );
        assert_eq!(
            RequestTelemetry {
                faults: None,
                tt: Some(Outcome::Used),
            }
            .log_suffix(),
            " tt=used"
        );

        let value: Value = serde_json::from_slice(&Telemetry::default().to_json_bytes()).unwrap();
        assert_eq!(
            value,
            json!({
                "threadRusageSupported": THREAD_RUSAGE_SUPPORTED,
                "pageFaults": {
                    "requests": 0,
                    "warmRequests": 0,
                    "warmUsTotal": 0,
                    "coldRequests": 0,
                    "coldUsTotal": 0,
                    "majfltTotal": 0,
                    "majfltMax": 0,
                    "minfltTotal": 0,
                    "buckets": {
                        "0": 0,
                        "1-10": 0,
                        "11-100": 0,
                        "101-1000": 0,
                        ">1000": 0,
                    }
                },
                "turnTable": {
                    "bike": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                    "walk": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                    "car": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                },
                "matrixTurnTable": {
                    "bike": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                    "walk": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                    "car": { "used": 0, "viaBanFallback": 0, "ineligible": 0, "noPublicRoute": 0, "unpackFallback": 0 },
                }
            })
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn thread_rusage_succeeds_on_linux() {
        let before = thread_rusage().expect("RUSAGE_THREAD on linux");
        let after = thread_rusage().expect("RUSAGE_THREAD on linux");
        assert!(after.majflt >= before.majflt);
        assert!(after.minflt >= before.minflt);
    }
}
