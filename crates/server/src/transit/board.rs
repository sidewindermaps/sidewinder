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
        let audience = if PUBLIC {
            crate::clients::Access::Public
        } else {
            crate::clients::Access::Internal
        };
        let map = pick_transit_point(&self.maps, audience, at, true).ok_or_else(no_transit)?;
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
        self.transit_sources_for(crate::clients::Access::Internal)
    }

    pub(super) fn transit_sources_for(&self, access: crate::clients::Access) -> Value {
        json!({"regions": self.maps.iter().filter_map(|m| m.transit.as_ref().map(|t| {
            let mut v = t.sources(access);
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
        let audience = if PUBLIC {
            crate::clients::Access::Public
        } else {
            crate::clients::Access::Internal
        };
        let map = pick_transit_pair(&self.maps, audience, a, b, true).ok_or_else(no_transit)?;
        let tr = map.transit.as_ref().unwrap();
        let allowed = |route: u32| !PUBLIC || tr.public_routes[route as usize];
        let p = self.builtin("walk", "direct");
        let m = map.metric(&p);
        let ctx = TransitEndsCtx { map, tr, m: &m, control };
        let mut access = self.transit_ends(
            &ctx,
            a,
            TransitEndsWalk {
                forward: true,
                limit: ACCESS_WIDE_S,
                pace: 5.0 / 3.6,
                nominal: 5.0 / 3.6,
                buffer: BUFFER_FOOT_S,
            },
        )?;
        let mut egress = self.transit_ends(
            &ctx,
            b,
            TransitEndsWalk {
                forward: false,
                limit: ACCESS_WIDE_S,
                pace: 5.0 / 3.6,
                nominal: 5.0 / 3.6,
                buffer: 0.0,
            },
        )?;
        let usable = |s: u32| tr.tt.stop_routes(s).iter().any(|&[r, _]| allowed(r));
        access.stops.retain(|&(s, secs)| usable(s) && secs <= ACCESS_WIDE_S as u32);
        egress.stops.retain(|&(s, secs)| usable(s) && secs <= ACCESS_WIDE_S as u32);
        let zone = access.stops.iter().min_by_key(|&&(_, secs)| secs).map(|&(s, _)| tr.zone(s));
        let Some(zone) = zone.filter(|_| !egress.stops.is_empty()) else {
            return Ok(
                json!({"status":"unknown", "reason":"no_accessible_served_stops", "serviceDay":body.service_day, "attribution":[], "meta": self.meta(started, None, &[map])}),
            );
        };
        let pooled = tr.raptors.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let mut r = pooled.unwrap_or_else(|| Raptor::new(&tr.tt, plan::MAX_RIDES));
        let mut answer = sidewinder_transit::last::assess(
            &tr.tt,
            &mut r,
            &sidewinder_transit::last::Query {
                access: &access.stops,
                egress: &egress.stops,
                date,
                zone,
            },
            allowed,
            || control.request_result().is_err(),
        )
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
    use axum::http::{HeaderValue, header};
    let started = Instant::now();
    let mut out = app.transit_sources_for(access);
    out["meta"] = app.meta(started, None, &[]);
    let mut response = crate::answer(Ok(out));
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=300"));
    headers.insert(header::VARY, HeaderValue::from_static("Authorization"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn build_fixture_transit(dir: &crate::test_util::Temp, g: &'static Graph, all_internal: bool, name: &str) -> Transit {
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
        let mut t = sidewinder_transit::build::region(
            &ledger,
            "fixture",
            &fixtures.join("transit"),
            g,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            false,
        )
        .unwrap();
        if all_internal {
            for f in t.meta["feeds"].as_array_mut().unwrap() {
                f["clients"] = json!("internal");
            }
        }
        let path = dir.0.join(format!("{name}.transit"));
        t.write(&path).unwrap();
        Transit::load(&path, g).unwrap()
    }

    #[test]
    fn public_transit_selection_skips_shadowing_internal_only_region_and_prefers_owner() {
        let dir = crate::test_util::Temp::new();
        let g = crate::test_util::fixture_graph();
        let tr_internal = build_fixture_transit(&dir, g, true, "internal");
        let tr_public = build_fixture_transit(&dir, g, false, "public");
        let at = [-90.2436, 38.5960];
        let a = [-90.2436, 38.5905];
        let b = [-90.2440, 38.6175];

        // Map 0 has internal-only transit and owns the area; Map 1 has public transit.
        // Public callers must not be shadowed by Map 0 on trips, boards, or last-departure.
        let app = App::of(Map::new(g).with_region("region-internal").with_transit(tr_internal))
            .with_map(Map::new(g).with_region("region-public").with_transit(tr_public))
            .with_transit();

        assert_eq!(app.transit_map::<true>(a, b).unwrap().region(), "region-public");
        assert_eq!(app.transit_map::<false>(a, b).unwrap().region(), "region-internal");

        let time = Some("2026-11-02T07:00:00-06:00");
        let public_board = app.transit_board_for::<true>(at, time, 200.0).unwrap();
        assert!(!public_board["lines"].as_array().unwrap().is_empty(), "{public_board}");
        assert!(!public_board["attribution"].as_array().unwrap().is_empty(), "{public_board}");

        let body = LastDepartureBody {
            from: a.to_vec(),
            to: b.to_vec(),
            service_day: "2026-11-02".into(),
        };
        let pub_last = app.last_departure::<true>(&body, &SearchControl::request()).unwrap();
        assert_eq!(pub_last["meta"]["maps"][0]["region"], "region-public");
        assert!(!pub_last["attribution"].as_array().unwrap().is_empty(), "{pub_last}");
        let int_last = app.last_departure::<false>(&body, &SearchControl::request()).unwrap();
        assert_eq!(int_last["meta"]["maps"][0]["region"], "region-internal");

        // Overlapping regions both carrying public transit: owning region wins over band.
        let tr_band = build_fixture_transit(&dir, g, false, "band");
        let tr_owner = build_fixture_transit(&dir, g, false, "owner");
        let band = Map::new(g)
            .with_region("band")
            .with_area(Coverage::from_rows(0.1, &[[385, -904, -904]]))
            .with_transit(tr_band);
        let owner = Map::new(g)
            .with_region("owner")
            .with_area(Coverage::from_rows(0.1, &[[385, -903, -903], [386, -903, -903]]))
            .with_transit(tr_owner);
        let overlap = App::of(band).with_map(owner).with_transit();
        assert_eq!(overlap.transit_map::<true>(a, b).unwrap().region(), "owner");
        assert_eq!(overlap.transit_map::<false>(a, b).unwrap().region(), "owner");
        assert_eq!(
            pick_transit_point(&overlap.maps, crate::clients::Access::Public, at, true).unwrap().region(),
            "owner"
        );
        let overlap_last = overlap.last_departure::<true>(&body, &SearchControl::request()).unwrap();
        assert_eq!(overlap_last["meta"]["maps"][0]["region"], "owner");
    }

    #[tokio::test]
    async fn transit_board_rejects_unknown_query_parameters() {
        let dir = crate::test_util::Temp::new();
        let g = crate::test_util::fixture_graph();
        let tr = build_fixture_transit(&dir, g, false, "query-strict");
        let app = Arc::new(App::of(Map::new(g).with_transit(tr)).with_transit());
        let res = crate::router(app)
            .oneshot(Request::get("/v1/transit/board?at=-90.2436,38.5960&bogus=1").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(res.into_body(), 4096).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "bad_request");
    }

    fn vary_tokens(headers: &axum::http::HeaderMap) -> Vec<String> {
        headers
            .get_all(axum::http::header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .map(|s| s.trim().to_ascii_lowercase())
            .collect()
    }

    #[tokio::test]
    async fn transit_sources_is_keyless_for_public_feeds_on_keyed_server() {
        use crate::admission::{Keys, Presented, Refusal, Who};
        use crate::clients::{Identity, Store, hash};
        use crate::gates::Capability;
        use axum::http::header;

        let dir = crate::test_util::Temp::new();
        let g = crate::test_util::fixture_graph();
        let tr_internal = build_fixture_transit(&dir, g, true, "src-internal");
        let tr_public = build_fixture_transit(&dir, g, false, "src-public");
        let mut store = Store::defaults();
        store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
        store.add_hash("int", hash("int-key")).unwrap();
        store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
        store.add_hash("pub", hash("pub-key")).unwrap();
        store.add("web".into(), "Web".into(), "standard".into()).unwrap();
        store
            .add_hash_with_origins("web", hash("web-key"), vec!["https://app.example.com".into()])
            .unwrap();
        store.write(&dir.store()).unwrap();

        let app = Arc::new(
            App::of(Map::new(g).with_region("region-internal").with_transit(tr_internal))
                .with_map(Map::new(g).with_region("region-public").with_transit(tr_public))
                .with_transit()
                .with_clients(dir.store())
                .unwrap(),
        );
        let r = crate::router(app);

        // Keyless request on standalone ClientKeys server -> 200, public audience only.
        let res = r
            .clone()
            .oneshot(Request::get("/v1/transit/sources").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "private, max-age=300");
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        let vary = vary_tokens(res.headers());
        assert!(vary.contains(&"authorization".to_string()), "{vary:?}");
        assert!(vary.contains(&"origin".to_string()), "{vary:?}");
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        let regions = body["regions"].as_array().unwrap();
        let int_reg = regions.iter().find(|reg| reg["region"] == "region-internal").unwrap();
        let pub_reg = regions.iter().find(|reg| reg["region"] == "region-public").unwrap();
        assert_eq!(int_reg["feeds"], json!([]));
        assert_eq!(int_reg["validUntil"], Value::Null);
        assert_eq!(pub_reg["feeds"].as_array().unwrap().len(), 2);

        // Internal key still sees internal feeds; server key receives no ACAO or Vary: Origin.
        let res = r
            .clone()
            .oneshot(
                Request::get("/v1/transit/sources")
                    .header(header::AUTHORIZATION, "Bearer int-key")
                    .header(header::ORIGIN, "https://app.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CACHE_CONTROL], "private, max-age=300");
        assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        assert_eq!(vary_tokens(res.headers()), vec!["authorization"]);
        let body: Value = serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        let int_reg = body["regions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|reg| reg["region"] == "region-internal")
            .unwrap();
        assert_eq!(int_reg["feeds"].as_array().unwrap().len(), 2);

        // Keyless with allowed-scheme Origin -> ACAO: * and Vary: Authorization + Origin.
        for origin in ["https://app.example.com", "http://localhost:8080", "capacitor://localhost"] {
            let res = r
                .clone()
                .oneshot(Request::get("/v1/transit/sources").header(header::ORIGIN, origin).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{origin}");
            assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*", "{origin}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none(), "{origin}");
            let vary = vary_tokens(res.headers());
            assert!(vary.contains(&"authorization".to_string()), "{origin}: {vary:?}");
            assert!(vary.contains(&"origin".to_string()), "{origin}: {vary:?}");
        }

        // Keyless with disallowed or malformed Origin -> no ACAO, still Vary: Authorization + Origin.
        for origin in ["ftp://example.com", "javascript://alert(1)", "capacitor://evil.example", "null"] {
            let res = r
                .clone()
                .oneshot(Request::get("/v1/transit/sources").header(header::ORIGIN, origin).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "{origin}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{origin}");
            let vary = vary_tokens(res.headers());
            assert!(vary.contains(&"authorization".to_string()), "{origin}: {vary:?}");
            assert!(vary.contains(&"origin".to_string()), "{origin}: {vary:?}");
        }

        // Invalid or duplicate Authorization -> 401 without ACAO.
        for bad in ["Bearer wrong", "Bearer ", "", "Basic int-key"] {
            let res = r
                .clone()
                .oneshot(
                    Request::get("/v1/transit/sources")
                        .header(header::AUTHORIZATION, bad)
                        .header(header::ORIGIN, "https://app.example.com")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{bad:?}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{bad:?}");
        }
        let dup = r
            .clone()
            .oneshot(
                Request::get("/v1/transit/sources")
                    .header(header::AUTHORIZATION, "Bearer int-key")
                    .header(header::AUTHORIZATION, "Bearer pub-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup.status(), StatusCode::UNAUTHORIZED);

        // Browser key: allowed origin echoes origin; denied/missing origin -> 403 origin_not_allowed.
        let ok_web = r
            .clone()
            .oneshot(
                Request::get("/v1/transit/sources")
                    .header(header::AUTHORIZATION, "Bearer web-key")
                    .header(header::ORIGIN, "https://app.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_web.status(), StatusCode::OK);
        assert_eq!(ok_web.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://app.example.com");
        let vary = vary_tokens(ok_web.headers());
        assert!(vary.contains(&"authorization".to_string()), "{vary:?}");
        assert!(vary.contains(&"origin".to_string()), "{vary:?}");

        for origin in [Some("https://evil.example"), None] {
            let mut req = Request::get("/v1/transit/sources").header(header::AUTHORIZATION, "Bearer web-key");
            if let Some(o) = origin {
                req = req.header(header::ORIGIN, o);
            }
            let res = r.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{origin:?}");
            assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(), "{origin:?}");
            let v: Value = serde_json::from_slice(&to_bytes(res.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(v["code"], "origin_not_allowed", "{origin:?}");
        }

        // POST without auth -> 405 with Allow: GET without reading body.
        let post_res = r
            .oneshot(Request::post("/v1/transit/sources").body(Body::new(crate::test_util::UnreadBody)).unwrap())
            .await
            .unwrap();
        assert_eq!(post_res.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(post_res.headers()[header::ALLOW], "GET");

        // Key whose plan lacks TRANSIT still gets 403 not_in_plan; keyless stays 200.
        struct RefuseTransit(Arc<crate::clients::ClientKeys>);
        impl Keys for RefuseTransit {
            fn identify(&self, key: &Presented) -> Who {
                self.0.identify(key)
            }
            fn open(&self) -> bool {
                self.0.open()
            }
            fn refuse(&self, who: &Identity, uses: &[Capability]) -> Option<Refusal> {
                if !who.plan.internal && uses.contains(&Capability::TRANSIT) {
                    Some(Refusal {
                        capability: Capability::TRANSIT,
                        name: "transit".into(),
                    })
                } else {
                    None
                }
            }
        }
        let gated_base = App::of(
            Map::new(g)
                .with_region("region-public")
                .with_transit(build_fixture_transit(&dir, g, false, "src-gated")),
        )
        .with_transit()
        .with_clients(dir.store())
        .unwrap();
        let wrapper = Arc::new(RefuseTransit(gated_base.client_keys().clone()));
        let gated_r = crate::router(Arc::new(gated_base.with_key_source(wrapper)));

        let keyed_refused = gated_r
            .clone()
            .oneshot(
                Request::get("/v1/transit/sources")
                    .header(header::AUTHORIZATION, "Bearer pub-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(keyed_refused.status(), StatusCode::FORBIDDEN);
        let vary = vary_tokens(keyed_refused.headers());
        assert!(vary.contains(&"authorization".to_string()), "{vary:?}");
        let v: Value = serde_json::from_slice(&to_bytes(keyed_refused.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(v["code"], "not_in_plan");
        assert_eq!(v["feature"], "transit");

        let anon_ok = gated_r.oneshot(Request::get("/v1/transit/sources").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(anon_ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn public_health_filters_internal_transit_feeds_valid_until_and_coverage() {
        use crate::clients::{Store, hash};
        use axum::http::header;

        let dir = crate::test_util::Temp::new();
        let g = crate::test_util::fixture_graph();
        let tr_internal = build_fixture_transit(&dir, g, true, "hlth-internal");
        let tr_public = build_fixture_transit(&dir, g, false, "hlth-public");

        // Build a mixed timetable: first feed held `"clients": "internal"`, second feed public.
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let ledger = sidewinder_transit::ledger::Ledger::read(&fixtures.join("transit/feeds.json")).unwrap();
        let mut mixed_t = sidewinder_transit::build::region(
            &ledger,
            "fixture",
            &fixtures.join("transit"),
            g,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            false,
        )
        .unwrap();
        let mixed_feeds = mixed_t.meta["feeds"].as_array_mut().unwrap();
        assert_eq!(mixed_feeds.len(), 2);
        let held_feed_id = mixed_feeds[0]["id"].as_str().unwrap().to_string();
        let public_feed_id = mixed_feeds[1]["id"].as_str().unwrap().to_string();
        mixed_feeds[0]["clients"] = json!("internal");
        mixed_feeds[0]["validTo"] = json!("2026-11-05");
        mixed_feeds[1]["validTo"] = json!("2026-12-15");
        let mixed_path = dir.0.join("hlth-mixed.transit");
        mixed_t.write(&mixed_path).unwrap();
        let tr_mixed = Transit::load(&mixed_path, g).unwrap();

        let mut store = Store::defaults();
        store.add("int".into(), "Internal".into(), "internal".into()).unwrap();
        store.add_hash("int", hash("int-key")).unwrap();
        store.add("pub".into(), "Public".into(), "standard".into()).unwrap();
        store.add_hash("pub", hash("pub-key")).unwrap();
        store.write(&dir.store()).unwrap();

        let app = Arc::new(
            App::of(Map::new(g).with_region("region-internal").with_transit(tr_internal))
                .with_map(Map::new(g).with_region("region-mixed").with_transit(tr_mixed))
                .with_map(Map::new(g).with_region("region-public").with_transit(tr_public))
                .with_transit()
                .with_clients(dir.store())
                .unwrap(),
        );
        let r = crate::router(app);

        let fetch = |uri: &'static str, auth: Option<&'static str>| {
            let r = r.clone();
            async move {
                let mut req = Request::get(uri);
                if let Some(a) = auth {
                    req = req.header(header::AUTHORIZATION, a);
                }
                let res = r.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                assert_eq!(res.status(), StatusCode::OK);
                serde_json::from_slice::<Value>(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap()
            }
        };
        let region_entry = |body: &Value, name: &str| -> Value { body["maps"].as_array().unwrap().iter().find(|m| m["region"] == name).unwrap().clone() };

        // Unauthenticated and public-tier key: both compact and `?coverage=1`.
        for auth in [None, Some("Bearer pub-key")] {
            for (uri, want_rows) in [("/v1/health", false), ("/v1/health?coverage=1", true)] {
                let body = fetch(uri, auth).await;

                // Internal-only region omits `transit` completely on public health.
                let reg_int = region_entry(&body, "region-internal");
                assert!(reg_int.get("transit").is_none(), "{uri} auth={auth:?} leaked internal-only transit: {reg_int}");

                // Mixed region exposes ONLY the public feed, public validUntil, and public coverage.
                let reg_mix = region_entry(&body, "region-mixed");
                let tr = &reg_mix["transit"];
                assert_eq!(tr["feeds"], json!([public_feed_id]), "{uri} auth={auth:?}: {tr}");
                assert!(!tr["feeds"].as_array().unwrap().iter().any(|f| f == &held_feed_id));
                assert_eq!(tr["validUntil"], json!("2026-12-15"), "{uri} auth={auth:?}: {tr}");
                assert_eq!(tr["coverage"]["rows"].is_array(), want_rows, "{uri} auth={auth:?}: {tr}");

                // Fully public region keeps both public feeds.
                let reg_pub = region_entry(&body, "region-public");
                assert_eq!(reg_pub["transit"]["feeds"].as_array().unwrap().len(), 2);
                assert_eq!(reg_pub["transit"]["coverage"]["rows"].is_array(), want_rows);
            }
        }

        // Internal key sees all feeds (including held feeds) and full coverage.
        let int_body = fetch("/v1/health", Some("Bearer int-key")).await;
        let int_only = region_entry(&int_body, "region-internal");
        assert_eq!(int_only["transit"]["feeds"].as_array().unwrap().len(), 2);
        assert!(int_only["transit"]["coverage"]["rows"].is_array());
        let int_mixed = region_entry(&int_body, "region-mixed");
        let mixed_ids: Vec<&str> = int_mixed["transit"]["feeds"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(mixed_ids.contains(&held_feed_id.as_str()));
        assert!(mixed_ids.contains(&public_feed_id.as_str()));
    }
}
