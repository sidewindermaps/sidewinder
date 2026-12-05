//! What a stop or region has: `GET /v1/transit/board`, a station's next
//! departures; `GET /v1/transit/sources`, the feeds and their credits;
//! `POST /v1/transit/last-departure`, the last way home on a service day.

use super::*;

impl App {
    /// GET /v1/transit/board: a station's lines and their next departures.
    pub fn transit_board(&self, at: [f64; 2], time: Option<&str>, radius: f64) -> Result<Value, Problem> {
        self.transit_board_for::<false>(at, time, radius)
    }

    pub(super) fn transit_board_for<const PUBLIC: bool>(&self, at: [f64; 2], time: Option<&str>, radius: f64) -> Result<Value, Problem> {
        let map = self
            .maps
            .iter()
            .find(|m| m.holds(at) && m.transit.as_ref().is_some_and(|t| t.holds(at)))
            .ok_or_else(no_transit)?;
        let tr = map.transit.as_ref().unwrap();
        let tt = &tr.tt;
        let when = match time {
            Some(s) => plan::parse_iso(s).ok_or_else(|| Problem::bad("Times are ISO 8601 with an offset."))?,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
        };
        let mut stops = tr.near(at, radius);
        stops.sort_by(|x, y| x.1.total_cmp(&y.1));
        // Neither departures nor the board's name may come from a held feed.
        let ids: Vec<u32> = stops
            .iter()
            .map(|s| s.0)
            .filter(|&s| !PUBLIC || tt.stop_routes(s).iter().any(|&[r, _]| tr.public_routes[r as usize]))
            .collect();
        let lines = if PUBLIC {
            plan::board_filtered(tt, &ids, when - tt.t0, 2, |r| tr.public_routes[r as usize])
        } else {
            plan::board(tt, &ids, when - tt.t0, 2)
        };
        // The station's name: its trains' nearest stop, else the nearest.
        let is_train = |s: u32| {
            tt.stop_routes(s)
                .iter()
                .any(|&[r, _]| (!PUBLIC || tr.public_routes[r as usize]) && bikes::shown(tt.line_of(r).mode) == "train")
        };
        let named = ids.iter().copied().find(|&s| is_train(s)).or(ids.first().copied());
        let name = named.map_or(String::new(), |s| {
            let stop = &tt.stops[s as usize];
            // A shared station's label may itself have come from a held feed.
            let name = if PUBLIC { stop.name } else { tt.stations[stop.station as usize].name };
            tt.str(name).to_string()
        });
        let tz = named.map_or(chrono_tz::UTC, |s| tr.zone(s));
        let mut out: Vec<(u8, String, String, u16, Value)> = lines
            .iter()
            .filter(|l| !l.departures.is_empty())
            .map(|l| {
                let line = &tt.lines[l.line as usize];
                let kind = bikes::shown(line.mode);
                let order = match kind {
                    "train" => 0,
                    "ferry" => 1,
                    _ => 2,
                };
                let toward = toward(tt.str(l.headsign));
                let name = tt.str(line.name).to_string();
                (
                    order,
                    name.clone(),
                    toward.clone(),
                    line.feed,
                    json!({
                        "kind": kind,
                        "name": name,
                        "short": tt.str(line.short),
                        "toward": toward,
                        "color": colour(line.color),
                        "textColor": colour(line.text),
                        "departures": l.departures.iter().map(|&d| plan::local_iso(tt.unix(d), tz, true)).collect::<Vec<_>>(),
                    }),
                )
            })
            .collect();
        out.sort_by(|x, y| (x.0, &x.1, &x.2).cmp(&(y.0, &y.1, &y.2)));
        out.dedup_by(|x, y| x.1 == y.1 && x.2 == y.2);
        // The feeds behind the lines shown, credited as /v1/transit credits them.
        let mut feeds: Vec<u16> = Vec::new();
        for x in &out {
            if !feeds.contains(&x.3) {
                feeds.push(x.3);
            }
        }
        Ok(json!({
            "name": name,
            "lines": out.into_iter().map(|x| x.4).collect::<Vec<_>>(),
            "attribution": attribution(tt, &feeds),
        }))
    }

    /// GET /v1/transit/sources: each region's feeds, credits and licences.
    pub fn transit_sources(&self) -> Value {
        self.transit_sources_for::<false>()
    }

    pub(super) fn transit_sources_for<const PUBLIC: bool>(&self) -> Value {
        json!({"regions": self.maps.iter().filter_map(|m| m.transit.as_ref().map(|t| {
            let mut v = t.sources::<PUBLIC>();
            v["region"] = json!(m.region());
            v
        })).collect::<Vec<_>>()})
    }
}

/// Deliberately small read-only addition: walking, all served transit modes.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LastDepartureBody {
    pub from: Vec<f64>,
    pub to: Vec<f64>,
    pub service_day: String,
}

impl App {
    pub(super) fn last_departure<const PUBLIC: bool>(&self, body: &LastDepartureBody, control: &SearchControl) -> Result<Value, Problem> {
        let started = Instant::now();
        let a = point(&body.from)?;
        let b = point(&body.to)?;
        let date = chrono::NaiveDate::parse_from_str(&body.service_day, "%Y-%m-%d").map_err(|_| Problem::bad("serviceDay is YYYY-MM-DD."))?;
        if !(1970..=2100).contains(&chrono::Datelike::year(&date)) {
            return Err(Problem::bad("serviceDay is between 1970 and 2100."));
        }
        let map = self
            .maps
            .iter()
            .find(|m| m.holds(a) && m.holds(b) && m.transit.as_ref().is_some_and(|t| t.holds(a) || t.holds(b)))
            .ok_or_else(no_transit)?;
        let tr = map.transit.as_ref().unwrap();
        let allowed = |route: u32| !PUBLIC || tr.public_routes[route as usize];
        let p = self.builtin("walk", "direct");
        let m = crate::avoid::Avoid::default().resolve(map, &p).metric;
        let mut access = self.transit_ends(map, tr, &m, a, true, ACCESS_WIDE_S, 5.0 / 3.6, 5.0 / 3.6, BUFFER_FOOT_S, control)?;
        let mut egress = self.transit_ends(map, tr, &m, b, false, ACCESS_WIDE_S, 5.0 / 3.6, 5.0 / 3.6, 0.0, control)?;
        let usable = |s: u32| tr.tt.stop_routes(s).iter().any(|&[r, _]| allowed(r));
        access.stops.retain(|&(s, secs)| usable(s) && secs <= ACCESS_WIDE_S as u32);
        egress.stops.retain(|&(s, secs)| usable(s) && secs <= ACCESS_WIDE_S as u32);
        let zone = access.stops.iter().min_by_key(|&&(_, secs)| secs).map(|&(s, _)| tr.zone(s));
        let Some(zone) = zone.filter(|_| !egress.stops.is_empty()) else {
            return Ok(
                json!({"status":"unknown", "reason":"no_accessible_served_stops", "serviceDay":body.service_day, "attribution":[], "meta": self.meta(started, None, &[map])}),
            );
        };
        let mut r = tr
            .raptors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Raptor::new(&tr.tt, plan::MAX_RIDES + 1));
        let mut answer = sidewinder_transit::last::assess(&tr.tt, &mut r, &access.stops, &egress.stops, date, zone, allowed, || {
            control.request_result().is_err()
        })
        .map_err(|_| Problem::new(500, "internal", "Couldn't check the last departure."))?;
        tr.raptors.lock().unwrap_or_else(PoisonError::into_inner).push(r);
        answer.value["attribution"] = json!(attribution(&tr.tt, &answer.feeds));
        answer.value["meta"] = self.meta(started, None, &[map]);
        Ok(answer.value)
    }
}

pub(super) async fn last_departure_handler(
    State(app): State<Arc<App>>,
    Extension(crate::gates::Grant { access, .. }): Extension<crate::gates::Grant>,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(v)) => crate::street::fields::<LastDepartureBody>(v, "last-departure").map_err(|p| crate::answer(Err(p))),
        Err(e) => Err(crate::unreadable(e)),
    };
    match body {
        Ok(body) => {
            crate::admission::run(app, "transit last-departure".into(), move |app, control| {
                if access == crate::clients::Access::Public {
                    app.last_departure::<true>(&body, control)
                } else {
                    app.last_departure::<false>(&body, control)
                }
            })
            .await
        }
        Err(r) => r,
    }
}

pub(super) async fn transit_board_handler(
    State(app): State<Arc<App>>,
    Extension(crate::gates::Grant { access, .. }): Extension<crate::gates::Grant>,
    q: Result<Query<BoardQuery>, QueryRejection>,
) -> Response {
    let Query(q) = match q {
        Ok(q) => q,
        Err(e) => return crate::answer(Err(Problem::bad(format!("Couldn't read that request: {}", e.body_text())))),
    };
    let at = match parse_at(&q.at) {
        Ok(at) => at,
        Err(p) => return crate::answer(Err(p)),
    };
    let radius = q.radius.unwrap_or(150.0);
    if !(radius > 0.0 && radius <= 300.0) {
        return crate::answer(Err(Problem::bad("radius is up to 300 metres.")));
    }
    let started = Instant::now();
    crate::admission::run(app, "transit board".into(), move |app, _| {
        if access == crate::clients::Access::Public {
            app.transit_board_for::<true>(at, q.time.as_deref(), radius)
        } else {
            app.transit_board(at, q.time.as_deref(), radius)
        }
        .map(|mut out| {
            out["meta"] = app.meta(started, None, &[]);
            out
        })
    })
    .await
}

pub(super) async fn transit_sources_handler(
    State(app): State<Arc<App>>,
    Extension(crate::gates::Grant { access, .. }): Extension<crate::gates::Grant>,
) -> Response {
    let started = Instant::now();
    let mut out = if access == crate::clients::Access::Public {
        app.transit_sources_for::<true>()
    } else {
        app.transit_sources()
    };
    out["meta"] = app.meta(started, None, &[]);
    crate::answer(Ok(out))
}
