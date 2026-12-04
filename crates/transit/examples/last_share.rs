//! Last-departure answers for bench/transit/last_pairs.json on one timetable,
//! without a map (#199). Access and egress are the stops within 45 minutes'
//! walk at 5 km/h, by straight line times 1.3, plus the server's one-minute
//! boarding buffer at the start; the zone is the nearest stop's, as the
//! server's. So answers can differ from the live API's, which walks the map;
//! comparing two engines on one timetable is like for like.
//!
//! cargo run --release -p sidewinder-transit --example last_share -- \
//!     <timetable> <region> bench/transit/last_pairs.json > answers.jsonl
use chrono::NaiveDate;
use serde_json::{Value, json};
use sidewinder_transit::{last, plan, raptor::Raptor, tt::Timetable};
use std::path::Path;

const ACCESS_S: f64 = 2700.0;
const BUFFER_S: f64 = 60.0;
const DETOUR: f64 = 1.3;
const WALK_MPS: f64 = 5.0 / 3.6;

fn metres(a: [f64; 2], b: [f64; 2]) -> f64 {
    let (la, lb) = (a[1].to_radians(), b[1].to_radians());
    let dl = (b[0] - a[0]).to_radians();
    let h = ((lb - la) / 2.0).sin().powi(2) + la.cos() * lb.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * h.sqrt().asin()
}

fn ends(tt: &Timetable, p: [f64; 2], buffer: f64) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for (i, s) in tt.stops.iter().enumerate() {
        let q = [f64::from(s.lon) * 1e-7, f64::from(s.lat) * 1e-7];
        if (q[1] - p[1]).abs() > 0.05 {
            continue;
        }
        let secs = metres(p, q) * DETOUR / WALK_MPS + buffer;
        if secs <= ACCESS_S && !tt.stop_routes(i as u32).is_empty() {
            out.push((i as u32, secs.round() as u32));
        }
    }
    out
}

/// With EXPLAIN=<city>: the latest journey boarding in each two-hour
/// interval of the night, by line, to check a `throughNight` by hand.
fn explain(tt: &Timetable, r: &mut Raptor, access: &[(u32, u32)], egress: &[(u32, u32)], date: NaiveDate, zone: chrono_tz::Tz) {
    use chrono::TimeZone;
    let next = date.succ_opt().unwrap();
    let local = |h: u32| zone.from_local_datetime(&next.and_hms_opt(h, 0, 0).unwrap()).earliest().unwrap().timestamp() - tt.t0;
    for h in [0, 2, 4] {
        let (lo, hi) = (local(h), local(h + 2));
        let first = |trip: u32, day: i64, i: usize, _: u32| {
            let dep = tt.at(trip, day, i).1;
            dep >= lo && dep < hi && tt.provenance[trip as usize].timing != 2
        };
        let q = sidewinder_transit::raptor::Query {
            access,
            egress,
            time: hi + plan::HORIZON_S,
            horizon: lo - 2701,
            rides: plan::MAX_RIDES,
            route_ok: &|_| true,
            trip_ok: &|t, _, _, _| tt.provenance[t as usize].timing != 2,
        };
        let best = r.backward_first(tt, &q, &first).into_iter().max_by_key(|j| j.leave());
        let what = best.map(|j| {
            let lines: Vec<String> = j
                .legs
                .iter()
                .filter_map(|l| match l {
                    sidewinder_transit::raptor::Leg::Ride { route, dep, .. } => {
                        let line = tt.line_of(*route);
                        Some(format!(
                            "{} {} at {}",
                            tt.str(line.agency),
                            tt.str(line.name),
                            plan::local_iso(tt.unix(*dep), zone, true)
                        ))
                    }
                    _ => None,
                })
                .collect();
            format!(
                "leave {} ({} min): {}",
                plan::local_iso(tt.unix(j.leave()), zone, true),
                (j.arrive() - j.leave()) / 60,
                lines.join(", ")
            )
        });
        eprintln!("  {h:02}:00-{:02}:00 {}", h + 2, what.unwrap_or_else(|| "nothing".into()));
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let tt = Timetable::load(Path::new(&args[1]))?;
    let region = &args[2];
    if region == "feeds" {
        // Each feed's calendar and dropped trips, to choose service days.
        for f in tt.meta["feeds"].as_array().unwrap() {
            let dropped = &f["warnings"]["trips whose times go back or are missing at an end (dropped)"];
            println!("{} {} {} dropped {}", f["id"], f["validFrom"], f["validTo"], dropped);
        }
        return Ok(());
    }
    let spec: Value = serde_json::from_str(&std::fs::read_to_string(&args[3])?)?;
    let zones: Vec<chrono_tz::Tz> = tt.meta["timeZones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|z| z.as_str().and_then(|s| s.parse().ok()).unwrap_or(chrono_tz::UTC))
        .collect();
    let mut r = Raptor::new(&tt, plan::MAX_RIDES + 1);
    for day in spec["days"].as_array().unwrap() {
        let date = NaiveDate::parse_from_str(day.as_str().unwrap(), "%Y-%m-%d")?;
        for p in spec["pairs"].as_array().unwrap() {
            if p["region"] != region.as_str() {
                continue;
            }
            let pt = |k: &str| [p[k][0].as_f64().unwrap(), p[k][1].as_f64().unwrap()];
            let access = ends(&tt, pt("a"), BUFFER_S);
            let egress = ends(&tt, pt("b"), 0.0);
            let mut row = json!({"city": p["city"], "from": p["from"], "to": p["to"], "day": day,
                "access": access.len(), "egress": egress.len()});
            let Some(&(nearest, _)) = access.iter().min_by_key(|e| e.1) else {
                row["status"] = json!("unknown");
                row["reason"] = json!("no_accessible_served_stops");
                println!("{row}");
                continue;
            };
            let zone = zones[tt.stops[nearest as usize].tz as usize];
            if std::env::var("EXPLAIN").is_ok_and(|c| c == p["city"].as_str().unwrap_or("")) {
                explain(&tt, &mut r, &access, &egress, date, zone);
            }
            let started = std::time::Instant::now();
            let a = last::assess(&tt, &mut r, &access, &egress, date, zone, |_| true, || false);
            row["ms"] = json!(started.elapsed().as_millis());
            for k in ["status", "reason", "departure", "arrival"] {
                if let Some(v) = a.value.get(k) {
                    row[k] = v.clone();
                }
            }
            println!("{row}");
        }
    }
    Ok(())
}
