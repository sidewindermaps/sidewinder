//! Monthly limits: the month's count, its file, and the refusal.
use super::*;
use crate::test_util::Temp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// 2026-11-16 00:00:00 UTC.
const NOV_16: u64 = 1_794_787_200;
const KEY: &str = "p_00000000000000aa";

fn who(id: &str, plan: Plan) -> Identity {
    Identity::new(id, plan)
}
fn limited(daily: Option<u64>) -> Plan {
    Plan {
        requests_per_second: None,
        burst: None,
        daily_requests: daily,
        concurrent: Some(4),
        internal: false,
        ..Plan::internal()
    }
}

/// A day and a half of traffic on plans with no monthly limit, across a
/// midnight and a month's end: internal, a store plan at its daily limit, a
/// managed key with a refund, and late work. Returns each day file's name,
/// length and sha256, in name order.
fn day_files_after_null_traffic(dir: &Path) -> Vec<(String, usize, String)> {
    // The id is in the day files whose hashes are pinned below, so it keeps its bytes.
    let internal = who("internal", Plan::internal());
    let partner = who("partner", limited(Some(2)));
    let managed = who("p_0123456789abcdef", limited(Some(1000))).with_managed(true);
    let mut unix = NOV_16 + 14 * 86400 - 30; // 2026-11-29 23:59:30
    let meter = Meter::open_at(Some(dir.into()), unix)
        .unwrap()
        .with_managed_predicate(|id| id.starts_with("p_"));
    let mut late = Vec::new();
    for step in 0..3 {
        for _ in 0..3 {
            let (ticket, lease) = meter.begin(&internal, "/v1/route", crate::admission::QueueKind::Routing, unix, Instant::now());
            let ok = lease.is_ok();
            ticket.work(1, 10, 3);
            ticket.answer(if ok { 200 } else { 429 }, if ok { None } else { Some("rate_limited") });
            let (ticket, lease) = meter.begin(&partner, "/v1/route", crate::admission::QueueKind::Routing, unix, Instant::now());
            match lease {
                Ok(_) => ticket.answer(200, None),
                Err(_) => ticket.answer(429, Some("rate_limited")),
            }
        }
        let (ticket, lease) = meter.begin(&managed, "/v1/places/search", crate::admission::QueueKind::Search, unix, Instant::now());
        assert!(lease.is_ok());
        ticket.answer(503, Some("busy"));
        let (ticket, lease) = meter.begin(&managed, "/v1/route", crate::admission::QueueKind::Routing, unix, Instant::now());
        assert!(lease.is_ok());
        late.push(ticket);
        meter.flush_at(unix).unwrap();
        unix += if step == 0 { 60 } else { 86400 };
    }
    for ticket in late {
        ticket.work(2, 20, 5);
        ticket.answer(200, None);
    }
    meter.flush_at(unix).unwrap();
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if name.ends_with(".month.json") {
            continue; // The one addition: checked on its own below.
        }
        let bytes = std::fs::read(dir.join(&name)).unwrap();
        out.push((name, bytes.len(), format!("{:x}", Sha256::digest(&bytes))));
    }
    out.sort();
    out
}

/// Pinned golden hashes for day files written by null-limit traffic, proving
/// monthly tracking leaves day-file formatting unchanged.
#[test]
fn null_limits_leave_every_day_file_as_on_main() {
    let t = Temp::new();
    let expected = [
        ("2026-11-29.json", 1118, "b6606b38a335c90051264d3a73618887f1669568d3900a31deef18f761fe1979"),
        ("2026-11-30.json", 1118, "025c3d180a0afee88b87b0deed5f300596e2c94e46ef6cea05d5d89581a54831"),
        ("2026-12-01.json", 1118, "815e92ea4c3d98325cfecf600205b123794fad29deaeca0be048b7ea69c87d03"),
    ];
    let expected: Vec<_> = expected.iter().map(|(n, l, h)| (n.to_string(), *l, h.to_string())).collect();
    assert_eq!(day_files_after_null_traffic(&t.0), expected);
    // The month files beside them: every client's admitted requests, the
    // 29th's in November's (closed at the 30th), December's 1st in its own.
    let counts = json!({"p_0123456789abcdef": 1, "partner": 2, "internal": 3});
    assert_eq!(
        month_file(&t.0, "2026-11"),
        json!({"version": 1, "month": "2026-11", "before": "2026-11-30", "clients": counts})
    );
    assert_eq!(
        month_file(&t.0, "2026-12"),
        json!({"version": 1, "month": "2026-12", "before": "2026-12-02", "clients": counts})
    );
}

/// A managed key on a plan with a monthly limit and nothing else limited.
fn tier(monthly: Option<u64>, over: OverMonthly) -> Identity {
    who(
        KEY,
        Plan {
            monthly_requests: monthly,
            over_monthly: Some(over),
            ..limited(None)
        },
    )
    .with_managed(true)
}
/// One request at `unix`, answered as the server would: its code and
/// `Retry-After` if refused.
fn go(meter: &Arc<Meter>, id: &Identity, unix: u64) -> Result<(), (&'static str, u64)> {
    let (ticket, lease) = meter.begin(id, "/v1/route", crate::admission::QueueKind::Routing, unix, Instant::now());
    match lease {
        Ok(_) => {
            ticket.answer(200, None);
            Ok(())
        }
        Err(limit) => {
            ticket.answer(429, Some(limit.code));
            Err((limit.code, limit.seconds))
        }
    }
}
/// A month file without its day stamps (`month_stamps` has those).
fn month_file(dir: &Path, month: &str) -> Value {
    let mut v = month_raw(dir, month);
    v.as_object_mut().unwrap().remove("days").expect("the day stamps");
    v
}
fn month_raw(dir: &Path, month: &str) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join(format!("{month}.month.json"))).unwrap()).unwrap()
}
/// The days a month file says it covers.
fn month_stamps(dir: &Path, month: &str) -> Vec<String> {
    month_raw(dir, month)["days"].as_object().unwrap().keys().cloned().collect()
}
/// Whether the month file for `today` is trusted as it stands.
fn trusted(dir: &Path, today: &str) -> bool {
    MonthFile::read(dir, today).is_some()
}

#[test]
fn the_count_survives_a_flush_and_reopen_and_a_days_close_adds_to_the_month() {
    let t = Temp::new();
    let key = tier(Some(5), OverMonthly::Refuse);
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16).unwrap();
    for _ in 0..2 {
        go(&meter, &key, NOV_16 + 10).unwrap();
    }
    meter.flush_at(NOV_16 + 60).unwrap();
    drop(meter);
    // Reopened the same day: today's file carries the two.
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 + 120).unwrap();
    go(&meter, &key, NOV_16 + 120).unwrap();
    // The next day: the 16th closes into the month (3), and today starts at 0.
    let next = NOV_16 + 86400;
    go(&meter, &key, next).unwrap();
    meter.flush_at(next + 60).unwrap();
    assert_eq!(
        month_file(&t.0, "2026-11"),
        json!({"version": 1, "month": "2026-11", "before": "2026-11-17", "clients": {KEY: 3}})
    );
    drop(meter);
    // Reopened from the month file and today's: 4 used, one left.
    let meter = Meter::open_at(Some(t.0.clone()), next + 120).unwrap();
    go(&meter, &key, next + 120).unwrap();
    assert_eq!(go(&meter, &key, next + 121), Err(("monthly_limit", to_next_month(next + 121))));
    // Days later, still refused: the month, not the day.
    assert_eq!(go(&meter, &key, next + 5 * 86400).unwrap_err().0, "monthly_limit");
}

#[test]
fn a_day_closes_at_the_first_flush_after_midnight_without_a_request() {
    let t = Temp::new();
    let key = tier(Some(5), OverMonthly::Refuse);
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16).unwrap();
    for _ in 0..3 {
        go(&meter, &key, NOV_16).unwrap();
    }
    meter.flush_at(NOV_16 + 86400 + 5).unwrap();
    assert_eq!(
        month_file(&t.0, "2026-11"),
        json!({"version": 1, "month": "2026-11", "before": "2026-11-17", "clients": {KEY: 3}})
    );
    // Without a directory too: the closed day is evicted, its count kept.
    let meter = Meter::open_at(None, NOV_16).unwrap();
    for _ in 0..3 {
        go(&meter, &key, NOV_16).unwrap();
    }
    for d in 1..4 {
        meter.flush_at(NOV_16 + d * 86400).unwrap();
    }
    go(&meter, &key, NOV_16 + 3 * 86400).unwrap();
    go(&meter, &key, NOV_16 + 3 * 86400).unwrap();
    assert_eq!(go(&meter, &key, NOV_16 + 3 * 86400).unwrap_err().0, "monthly_limit");
}

#[test]
fn midnight_on_the_first_resets_the_month() {
    let t = Temp::new();
    let key = tier(Some(2), OverMonthly::Refuse);
    let dec_1 = 1_796_083_200; // 2026-12-01 00:00:00 UTC
    let meter = Meter::open_at(Some(t.0.clone()), dec_1 - 3 * 86400).unwrap();
    go(&meter, &key, dec_1 - 3 * 86400).unwrap();
    go(&meter, &key, dec_1 - 86400).unwrap();
    assert_eq!(go(&meter, &key, dec_1 - 1), Err(("monthly_limit", 1)));
    meter.flush_at(dec_1 - 1).unwrap();
    drop(meter);
    // A restart in the last second still counts November's.
    let meter = Meter::open_at(Some(t.0.clone()), dec_1 - 1).unwrap();
    assert_eq!(go(&meter, &key, dec_1 - 1), Err(("monthly_limit", 1)));
    go(&meter, &key, dec_1).unwrap();
    go(&meter, &key, dec_1 + 1).unwrap();
    assert_eq!(go(&meter, &key, dec_1 + 2).unwrap_err().0, "monthly_limit");
    meter.flush_at(dec_1 + 60).unwrap();
    drop(meter);
    // December's file starts empty; November's is left as it was.
    assert_eq!(month_file(&t.0, "2026-12")["clients"], json!({}));
    assert_eq!(month_file(&t.0, "2026-11")["clients"][KEY], 1);
    // Later in December, its 1st comes back from the day files.
    let meter = Meter::open_at(Some(t.0.clone()), dec_1 + 3 * 86400).unwrap();
    assert_eq!(go(&meter, &key, dec_1 + 3 * 86400).unwrap_err().0, "monthly_limit");
    // And January starts at zero.
    let meter = Meter::open_at(Some(t.0.clone()), dec_1 + 31 * 86400).unwrap();
    go(&meter, &key, dec_1 + 31 * 86400).unwrap();
}

#[test]
fn a_missing_changed_or_bad_month_file_is_rebuilt_from_the_day_files() {
    let t = Temp::new();
    let key = tier(Some(100), OverMonthly::Refuse);
    // Four requests on the 14th and three on the 15th, closed into the month.
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 - 2 * 86400).unwrap();
    for (at, n) in [(NOV_16 - 2 * 86400, 4), (NOV_16 - 86400, 3)] {
        for _ in 0..n {
            go(&meter, &key, at).unwrap();
        }
    }
    meter.flush_at(NOV_16 + 10).unwrap();
    drop(meter);
    let path = t.0.join("2026-11.month.json");
    let used = |at: u64| {
        let meter = Meter::open_at(Some(t.0.clone()), at).unwrap().with_managed_predicate(|id| id.starts_with("p_"));
        let state = meter.managed.lock().unwrap();
        state.month.closed.get(KEY).copied().unwrap_or(0)
    };
    assert_eq!(
        month_file(&t.0, "2026-11"),
        json!({"version": 1, "month": "2026-11", "before": "2026-11-16", "clients": {KEY: 7}})
    );
    assert_eq!(month_stamps(&t.0, "2026-11"), ["2026-11-14", "2026-11-15"]);
    assert!(trusted(&t.0, "2026-11-16"));
    // A good file is read, not rebuilt: a figure only it holds comes back,
    // whatever the files' times (equal ones included).
    let good = month_raw(&t.0, "2026-11");
    let mut file = good.clone();
    file["clients"][KEY] = json!(70);
    let write = |value: &Value| std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    write(&file);
    assert_eq!(used(NOV_16 + 20), 70);
    // Missing: the day files.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(used(NOV_16 + 20), 7);
    // Bad JSON, another version, another month, a bad count, no stamps: the day files.
    std::fs::write(&path, b"{").unwrap();
    assert_eq!(used(NOV_16 + 20), 7);
    let changed = |change: &dyn Fn(&mut Value)| {
        let mut v = file.clone();
        change(&mut v);
        v
    };
    for bad in [
        changed(&|v| v["version"] = json!(2)),
        changed(&|v| v["month"] = json!("2026-10")),
        changed(&|v| v["clients"][KEY] = json!("seventy")),
        changed(&|v| drop(v.as_object_mut().unwrap().remove("days"))),
        // Ending before a day file it doesn't cover, or after today (a clock set back).
        changed(&|v| v["before"] = json!("2026-11-15")),
        changed(&|v| v["before"] = json!("2026-11-20")),
    ] {
        write(&bad);
        assert_eq!(used(NOV_16 + 20), 7, "{bad}");
    }
    // A day file rewritten since (a crash between the day's write and the
    // month's): rebuilt, from the day file as it now is.
    write(&file);
    assert_eq!(used(NOV_16 + 20), 70);
    let mut day = Daily::read(&t.0, "2026-11-15").unwrap();
    day.clients.get_mut(KEY).unwrap().get_mut("/v1/route").unwrap().admitted = 5;
    atomic_write(&t.0.join("2026-11-15.json"), &serde_json::to_vec_pretty(&day).unwrap(), 0o644, false).unwrap();
    assert!(!trusted(&t.0, "2026-11-16"));
    assert_eq!(used(NOV_16 + 20), 9);
    // A day file it covers removed, or one it doesn't added: rebuilt.
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 + 20).unwrap();
    meter.flush_at(NOV_16 + 20).unwrap();
    assert!(trusted(&t.0, "2026-11-16"));
    std::fs::rename(t.0.join("2026-11-14.json"), t.0.join("aside")).unwrap();
    assert!(!trusted(&t.0, "2026-11-16"));
    std::fs::rename(t.0.join("aside"), t.0.join("2026-11-14.json")).unwrap();
    assert!(trusted(&t.0, "2026-11-16"));
    std::fs::write(t.0.join("2026-11-01.json"), serde_json::to_vec(&Daily::empty("2026-11-01".into())).unwrap()).unwrap();
    assert!(!trusted(&t.0, "2026-11-16"));
    std::fs::remove_file(t.0.join("2026-11-01.json")).unwrap();
    // Two days on, with no day files since, it still holds (and is rewritten).
    assert!(trusted(&t.0, "2026-11-18"));
    // A rebuilt month is written at the next flush.
    std::fs::remove_file(&path).unwrap();
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 + 300).unwrap();
    meter.flush_at(NOV_16 + 300).unwrap();
    assert_eq!(
        month_file(&t.0, "2026-11"),
        json!({"version": 1, "month": "2026-11", "before": "2026-11-16", "clients": {KEY: 9}})
    );
    assert!(trusted(&t.0, "2026-11-16"));
}

#[test]
fn a_late_answer_rewrites_the_closed_day_and_the_month_file_together() {
    let t = Temp::new();
    let key = tier(Some(100), OverMonthly::Refuse);
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 - 10).unwrap();
    go(&meter, &key, NOV_16 - 10).unwrap();
    let (late, lease) = meter.begin(&key, "/v1/route", crate::admission::QueueKind::Routing, NOV_16 - 10, Instant::now());
    let (work, _) = meter.begin(&key, "/v1/route", crate::admission::QueueKind::Routing, NOV_16 - 10, Instant::now());
    work.answer(200, None);
    meter.flush_at(NOV_16 + 5).unwrap();
    assert_eq!(month_file(&t.0, "2026-11")["clients"][KEY], 3);
    assert!(trusted(&t.0, "2026-11-16"));
    // Late work alone rewrites yesterday's file: the month file follows it.
    work.work(1, 2, 3);
    meter.flush_at(NOV_16 + 65).unwrap();
    assert!(trusted(&t.0, "2026-11-16"));
    // A late 503 busy refunds yesterday: both files change, and agree.
    drop(lease);
    late.answer(503, Some("busy"));
    meter.flush_at(NOV_16 + 125).unwrap();
    assert!(trusted(&t.0, "2026-11-16"));
    assert_eq!(month_file(&t.0, "2026-11")["clients"][KEY], 2);
    assert_eq!(month_totals(&t.0, "2026-11-15").unwrap()[KEY], 2);
}

#[test]
fn a_corrupt_day_file_is_left_out_of_a_rebuild_and_left_in_place() {
    let t = Temp::new();
    let key = tier(Some(100), OverMonthly::Refuse);
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 - 2 * 86400).unwrap();
    for at in [NOV_16 - 2 * 86400, NOV_16 - 86400] {
        go(&meter, &key, at).unwrap();
    }
    meter.flush_at(NOV_16 + 10).unwrap();
    drop(meter);
    std::fs::remove_file(t.0.join("2026-11.month.json")).unwrap();
    std::fs::write(t.0.join("2026-11-14.json"), b"{secret-marker").unwrap();
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 + 20)
        .unwrap()
        .with_managed_predicate(|id| id.starts_with("p_"));
    assert_eq!(meter.managed.lock().unwrap().month.closed.get(KEY), Some(&1));
    assert_eq!(std::fs::read(t.0.join("2026-11-14.json")).unwrap(), b"{secret-marker");
    // `sidewinder usage`'s month names the day, never its contents.
    let error = format!("{:#}", month_totals(&t.0, "2026-11-16").unwrap_err());
    assert!(error.contains("2026-11-14") && !error.contains("secret-marker"), "{error}");
    // The day itself still reads.
    assert!(Daily::read(&t.0, "2026-11-16").is_ok());
}

#[test]
fn the_halves_on_different_days_skip_the_month_write_and_keep_it_dirty() {
    let t = Temp::new();
    let ordinary = who("partner", limited(None));
    let key = tier(Some(100), OverMonthly::Refuse);
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 - 10).unwrap();
    go(&meter, &ordinary, NOV_16 - 10).unwrap();
    go(&meter, &key, NOV_16 - 10).unwrap();
    // The flush closes the 15th into both halves; while it holds the primary
    // half, a managed request a day later rolls the managed half on again.
    meter
        .flush_with(NOV_16 + 5, |managed| {
            if !managed {
                go(&meter, &key, NOV_16 + 86400).unwrap();
            }
        })
        .unwrap();
    assert!(!t.0.join("2026-11.month.json").exists());
    assert!(meter.state.lock().unwrap().month.dirty && meter.managed.lock().unwrap().month.dirty);
    // The next flush, on the 17th, writes it (the 17th is today, not closed).
    meter.flush_at(NOV_16 + 86400 + 5).unwrap();
    assert_eq!(
        month_file(&t.0, "2026-11"),
        json!({"version": 1, "month": "2026-11", "before": "2026-11-17", "clients": {KEY: 1, "partner": 1}})
    );
    assert!(!meter.state.lock().unwrap().month.dirty && !meter.managed.lock().unwrap().month.dirty);
}

#[test]
fn a_failed_month_write_keeps_it_dirty_and_the_next_flush_writes_it() {
    let t = Temp::new();
    let key = tier(Some(100), OverMonthly::Refuse);
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16 - 10).unwrap();
    go(&meter, &key, NOV_16 - 10).unwrap();
    let path = t.0.join("2026-11.month.json");
    std::fs::create_dir(&path).unwrap();
    assert!(meter.flush_at(NOV_16 + 5).is_err());
    assert!(meter.managed.lock().unwrap().month.dirty);
    // The day files were written first, and stay written.
    assert_eq!(Daily::read(&t.0, "2026-11-15").unwrap().clients[KEY]["/v1/route"].admitted, 1);
    std::fs::remove_dir(&path).unwrap();
    meter.flush_at(NOV_16 + 65).unwrap();
    assert_eq!(month_file(&t.0, "2026-11")["clients"][KEY], 1);
    assert!(!meter.managed.lock().unwrap().month.dirty);
    assert!(trusted(&t.0, "2026-11-16"));
}

#[test]
fn retry_after_is_exact_at_month_ends_of_28_29_30_and_31_days() {
    for (first, days) in [
        (1_769_904_000u64, 28u64), // 2026-02
        (1_832_976_000, 29),       // 2028-02
        (1_775_001_600, 30),       // 2026-04
        (1_767_225_600, 31),       // 2026-01
        (1_796_083_200, 31),       // 2026-12, into 2027
    ] {
        let end = first + days * 86400;
        assert!(day(first).ends_with("-01") && day(end).ends_with("-01") && day(end - 1) != day(end));
        assert_eq!(to_next_month(first), days * 86400);
        assert_eq!(to_next_month(first + 45_296), days * 86400 - 45_296);
        assert_eq!(to_next_month(end - 1), 1);
        // As a refusal gives it: refused on the month's last second, 1 to wait.
        let meter = Meter::open_at(None, first).unwrap();
        let key = tier(Some(1), OverMonthly::Refuse);
        go(&meter, &key, first).unwrap();
        assert_eq!(go(&meter, &key, first + 3600), Err(("monthly_limit", days * 86400 - 3600)));
        assert_eq!(go(&meter, &key, end - 1), Err(("monthly_limit", 1)));
        go(&meter, &key, end).unwrap();
    }
}

#[test]
fn refusals_do_not_spend_the_month_and_are_counted_as_monthly_limit() {
    let t = Temp::new();
    let key = tier(Some(2), OverMonthly::Refuse);
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16).unwrap();
    go(&meter, &key, NOV_16).unwrap();
    // A 503 busy after admission is refunded, as for the day.
    let (ticket, lease) = meter.begin(&key, "/v1/route", crate::admission::QueueKind::Routing, NOV_16, Instant::now());
    drop(lease.ok().unwrap());
    ticket.answer(503, Some("busy"));
    go(&meter, &key, NOV_16).unwrap();
    for _ in 0..3 {
        assert_eq!(go(&meter, &key, NOV_16 + 1).unwrap_err().0, "monthly_limit");
    }
    meter.flush_at(NOV_16 + 2).unwrap();
    let daily = Daily::read(&t.0, "2026-11-16").unwrap();
    let c = &daily.clients[KEY]["/v1/route"];
    assert_eq!((c.requests, c.admitted), (6, 2));
    assert_eq!(c.rejections["monthly_limit"], 3);
    assert_eq!(c.answers["4xx:monthly_limit"], 3);
    let summary = daily.summary();
    assert!(
        summary.lines().next().unwrap().ends_with("\tAUTH\tMONTHLY_LIMIT\tNOT_IN_PLAN\tPLAN_LIMIT") && summary.ends_with("\t0\t3\t0\t0\n"),
        "{summary}"
    );
    // The month is still two: a limit raised to three admits one more.
    go(&meter, &tier(Some(3), OverMonthly::Refuse), NOV_16 + 3).unwrap();
    meter.flush_at(NOV_16 + 4).unwrap();
    assert_eq!(month_totals(&t.0, "2026-11-16").unwrap()[KEY], 3);
}

#[test]
fn a_refund_after_midnight_comes_off_the_closed_day() {
    let key = tier(Some(2), OverMonthly::Refuse);
    let meter = Meter::open_at(None, NOV_16 - 1).unwrap();
    go(&meter, &key, NOV_16 - 1).unwrap();
    let (late, lease) = meter.begin(&key, "/v1/route", crate::admission::QueueKind::Routing, NOV_16 - 1, Instant::now());
    let lease = lease.ok().unwrap();
    // Midnight: the 15th closes with both admitted.
    assert_eq!(go(&meter, &key, NOV_16).unwrap_err().0, "monthly_limit");
    // Its answer is a 503 busy: refunded from the closed day and the month.
    drop(lease);
    late.answer(503, Some("busy"));
    go(&meter, &key, NOV_16 + 1).unwrap();
    assert_eq!(go(&meter, &key, NOV_16 + 2).unwrap_err().0, "monthly_limit");
    // A request that arrived before midnight but reached the meter after it
    // counts on its own day, and in the month.
    let meter = Meter::open_at(None, NOV_16 - 1).unwrap();
    go(&meter, &key, NOV_16).unwrap();
    go(&meter, &key, NOV_16 - 1).unwrap();
    assert_eq!(go(&meter, &key, NOV_16 + 1).unwrap_err().0, "monthly_limit");
}

#[test]
fn allow_never_refuses_and_store_plans_are_never_checked() {
    let meter = Meter::open_at(None, NOV_16).unwrap();
    let allow = tier(Some(2), OverMonthly::Allow);
    // A store plan with a monthly limit written by hand: it has no
    // `over_monthly`, so it's never checked.
    let store = who(
        "partner",
        Plan {
            monthly_requests: Some(2),
            ..limited(None)
        },
    );
    for i in 0..10 {
        go(&meter, &allow, NOV_16 + i * 3600).unwrap();
        go(&meter, &store, NOV_16 + i * 3600).unwrap();
    }
    // A tier with no monthly limit, whatever its rule.
    let open = tier(None, OverMonthly::Refuse);
    for _ in 0..10 {
        go(&meter, &who("p_00000000000000bb", open.plan.clone()), NOV_16 + 86400).unwrap();
    }
    // Allow still counts: the month file has them.
    let t = Temp::new();
    let meter = Meter::open_at(Some(t.0.clone()), NOV_16).unwrap();
    for _ in 0..4 {
        go(&meter, &allow, NOV_16).unwrap();
    }
    meter.flush_at(NOV_16 + 86400).unwrap();
    assert_eq!(month_file(&t.0, "2026-11")["clients"][KEY], 4);
}
