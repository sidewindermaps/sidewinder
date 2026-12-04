//! Clients, key store validation, hot reload, plan limits and access levels
//! through the production HTTP router.
mod support;

use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};
use sidewinder_server::admission::{ROUTING, identity};
use sidewinder_server::clients::{Access, Plan, Registry, Store, hash};
use sidewinder_server::{App, Endpoint, Family, Mount, clients, gates, maintenance, router, usage};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::Arc;
use std::time::Duration;
use support::{Temp, tower_grove};
use tower::ServiceExt;

const MAX_BODY: usize = 4 << 20;

fn store() -> Store {
    let mut store = Store::defaults();
    for (id, plan, key) in [("client-a", "internal", "fixture-secret"), ("second", "standard", "second-secret")] {
        store.add(id.into(), id.into(), plan.into()).unwrap();
        store.add_hash(id, hash(key)).unwrap();
    }
    store
}

fn app(temp: &Temp, store: &Store) -> Arc<App> {
    store.write(&temp.store()).unwrap();
    Arc::new(
        App::new(tower_grove())
            .with_workers(2)
            .with_keys(vec!["fixture-secret".into(), "env-only".into()])
            .with_clients(temp.store())
            .unwrap()
            .with_usage_dir(Some(temp.0.join("usage")))
            .unwrap(),
    )
}

async fn request(router: &axum::Router, endpoint: &str, key: &str, body: &str) -> Response {
    let req = Request::post(format!("/v1/{endpoint}"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    router.clone().oneshot(req).await.unwrap()
}

async fn value(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), MAX_BODY).await.unwrap()).unwrap()
}

#[test]
fn strict_store_validation_and_safe_errors() {
    let t = Temp::new("clients-strict");
    let good = serde_json::to_value(store()).unwrap();
    let mut invalid = vec![];
    for path in ["root", "plan", "client", "key"] {
        let mut v = good.clone();
        let object = match path {
            "root" => &mut v,
            "plan" => &mut v["plans"]["standard"],
            "client" => &mut v["clients"][0],
            _ => &mut v["clients"][0]["keys"][0],
        };
        object["unexpected"] = json!("sensitive-test-marker");
        invalid.push(v);
    }
    let mut v = good.clone();
    v["clients"][1]["id"] = v["clients"][0]["id"].clone();
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][1]["keys"][0]["sha256"] = v["clients"][0]["keys"][0]["sha256"].clone();
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][0]["plan"] = json!("missing");
    invalid.push(v);
    let mut v = good.clone();
    v["plans"]["trial"].as_object_mut().unwrap().remove("burst");
    invalid.push(v);
    let mut v = good.clone();
    v["plans"]["trial"]["burst"] = Value::Null;
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][0]["keys"][0]["created"] = json!("2026-02-30");
    invalid.push(v);
    let mut v = good.clone();
    v["clients"][0]["keys"][0]["sha256"] = json!("sensitive-test-marker");
    invalid.push(v);
    let mut v = good.clone();
    v["version"] = json!(2);
    invalid.push(v);
    for v in invalid {
        std::fs::write(t.store(), serde_json::to_vec(&v).unwrap()).unwrap();
        let error = Store::read(&t.store()).err().expect("invalid store accepted").to_string();
        assert!(!error.contains("sensitive-test-marker"));
        assert!(Registry::open(t.store()).is_err());
    }
    std::fs::write(t.store(), b"{").unwrap();
    assert!(Store::read(&t.store()).is_err());
    store().write(&t.store()).unwrap();
    assert!(Store::read(&t.store()).is_ok());
}

#[test]
fn reload_atomic_replacement_bad_file_and_revocation() {
    let t = Temp::new("clients-reload");
    let mut s = store();
    s.write(&t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    assert!(!registry.reload().unwrap());
    std::fs::write(t.store(), b"{bad").unwrap();
    assert!(registry.reload().is_err());
    assert_eq!(registry.identify(&hash("fixture-secret"), false).unwrap().id, "client-a");
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    assert!(registry.reload().unwrap());
    assert!(registry.identify(&hash("fixture-secret"), false).is_none());
    std::fs::remove_file(t.store()).unwrap();
    assert!(registry.reload().is_err());
    assert!(registry.identify(&hash("second-secret"), false).is_some());
}

#[tokio::test]
async fn migration_auth_bodies_and_health_plan_visibility() {
    let t = Temp::new("clients-migration");
    let mut s = store();
    let app = app(&t, &s);
    let router = router(app.clone());
    for (key, id) in [("fixture-secret", "client-a"), ("env-only", "env"), ("second-secret", "second")] {
        let headers = HeaderMap::from_iter([(header::AUTHORIZATION, format!("Bearer {key}").parse().unwrap())]);
        assert_eq!(identity(&app, &headers).unwrap().id, id);
    }
    for (key, internal) in [("fixture-secret", true), ("env-only", true), ("second-secret", false), ("unknown", false)] {
        let req = Request::get("/v1/health")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        let v = value(router.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(v["maps"][0].get("junctions").is_some(), internal);
        assert_eq!(v.get("clientStore").is_some(), internal);
        if internal {
            assert_eq!(v["clientStore"], "current");
        }
    }
    let unknown = request(&router, "route", "unknown", "{}").await;
    assert_eq!(unknown.status(), 401);
    let unknown = value(unknown).await;
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    app.client_keys().clients().unwrap().reload().unwrap();
    let revoked = request(&router, "route", "fixture-secret", "{}").await;
    assert_eq!(revoked.status(), 401);
    assert_eq!(value(revoked).await, unknown);
    let req = Request::post("/v1/route")
        .header(header::AUTHORIZATION, "Bearer env-only")
        .header(header::AUTHORIZATION, "Bearer second-secret")
        .body(Body::empty())
        .unwrap();
    let duplicate = router.oneshot(req).await.unwrap();
    assert_eq!(duplicate.status(), 401);
    assert_eq!(value(duplicate).await, unknown);
    app.usage().flush().unwrap();
    let d = usage::Daily::read(&t.0.join("usage"), &usage::today()).unwrap();
    assert_eq!(d.clients.len(), 1, "health GETs do not count");
    assert_eq!(d.clients["_unauthenticated"]["all"].requests, 3);
}

#[tokio::test]
async fn background_reload_revokes_without_restarting_router() {
    let t = Temp::new("clients-bg-reload");
    let mut s = store();
    let app = app(&t, &s);
    let router = router(app.clone());
    let (reload, flush) = maintenance(app);
    // Let the immediate tick see the original file, then exercise the next tick.
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if request(&router, "route", "fixture-secret", "{}").await.status() == 401 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    reload.abort();
    flush.abort();
}

#[tokio::test]
async fn token_and_daily_retry_after_headers() {
    let t = Temp::new("clients-retry-after");
    let mut s = store();
    let p = s.plans.get_mut("standard").unwrap();
    p.requests_per_second = Some(1);
    p.burst = Some(1);
    let app = app(&t, &s);
    let router = router(app.clone());
    let _ = request(&router, "route", "second-secret", "{}").await;
    let response = request(&router, "route", "second-secret", "{}").await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    s.plans.get_mut("standard").unwrap().daily_requests = Some(0);
    s.write(&t.store()).unwrap();
    app.client_keys().clients().unwrap().reload().unwrap();
    let before = usage::now();
    let response = request(&router, "route", "second-secret", "{}").await;
    let after = usage::now();
    assert_eq!(response.status(), 429);
    let retry: u64 = response.headers()[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!(retry == 86400 - before % 86400 || retry == 86400 - after % 86400);
}

#[test]
fn key_generation_atomic_modes_and_private_listing() {
    let t = Temp::new("clients-keygen");
    let mut s = store();
    s.write(&t.store()).unwrap();
    let before = std::fs::metadata(t.store()).unwrap();
    assert_eq!(before.mode() & 0o777, 0o640);
    std::fs::set_permissions(t.store(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let key = clients::new_key().unwrap();
    assert_eq!(key.len(), 46);
    assert!(key.starts_with("sw_"));
    assert!(key[3..].bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)));
    s.add_hash("second", hash(&key)).unwrap();
    s.write(&t.store()).unwrap();
    let after = std::fs::metadata(t.store()).unwrap();
    assert_ne!(before.ino(), after.ino());
    assert_eq!(after.uid(), before.uid());
    assert_eq!(after.gid(), before.gid());
    assert_eq!(after.mode() & 0o777, 0o600);
    assert!(!s.listing().contains(&key));
    assert!(!s.listing().contains(&hash(&key)));
}

#[tokio::test]
async fn store_route_answers_match_env_keys_byte_for_byte() {
    let g = tower_grove();
    let t = Temp::new("clients-parity");
    store().write(&t.store()).unwrap();
    let legacy = router(Arc::new(App::new(g).with_lazy_weights().with_keys(vec!["fixture-secret".into()])));
    let stored = router(Arc::new(
        App::new(g)
            .with_lazy_weights()
            .with_keys(vec!["fixture-secret".into()])
            .with_clients(t.store())
            .unwrap(),
    ));
    async fn without_time(response: Response) -> Vec<u8> {
        let mut text = String::from_utf8(to_bytes(response.into_body(), MAX_BODY).await.unwrap().to_vec()).unwrap();
        let engine = text.find("\"meta\":{").unwrap();
        let start = engine + text[engine..].find("\"ms\":").unwrap() + 5;
        let end = start + text[start..].find([',', '}']).unwrap();
        text.replace_range(start..end, "0");
        text.into_bytes()
    }
    for body in [
        json!({"waypoints": [[-90.2432, 38.6036], [-90.2600, 38.6080]], "profile": "safer"}),
        json!({"waypoints": [[-90.2590, 38.6076], [-90.2500, 38.6076]], "mode": "walk", "profile": "chill"}),
    ] {
        let raw = body.to_string();
        let a = request(&legacy, "route", "fixture-secret", &raw).await;
        let b = request(&stored, "route", "fixture-secret", &raw).await;
        assert_eq!(a.status(), 200);
        assert_eq!(a.status(), b.status());
        assert_eq!(without_time(a).await, without_time(b).await);
    }
}

#[tokio::test]
async fn environment_keys_follow_the_reloaded_internal_plan() {
    let t = Temp::new("clients-env-plan");
    let mut s = store();
    let app = app(&t, &s);
    let router = router(app.clone());
    assert_eq!(request(&router, "route", "env-only", "{}").await.status(), 400);
    s.plans.get_mut("internal").unwrap().daily_requests = Some(1);
    s.write(&t.store()).unwrap();
    app.client_keys().clients().unwrap().reload().unwrap();
    let response = request(&router, "route", "env-only", "{}").await;
    assert_eq!(response.status(), 429);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
    s.plans.remove("internal");
    assert!(s.validate().is_err());
}

#[tokio::test]
async fn unavailable_usage_directory_does_not_stop_requests() {
    let t = Temp::new("clients-bad-usage-dir");
    let path = t.0.join("not-a-directory");
    std::fs::write(&path, b"blocked").unwrap();
    let app = Arc::new(
        App::new(tower_grove())
            .with_keys(vec!["fixture-secret".into()])
            .with_usage_dir(Some(path))
            .unwrap(),
    );
    assert_eq!(request(&router(app.clone()), "route", "fixture-secret", "{}").await.status(), 400);
    assert!(app.usage().flush().is_err());
}

#[test]
fn server_never_writes_client_files_and_falls_back_only_when_valid() {
    let t = Temp::new("clients-last-good");
    let backup = t.0.join("clients.last-good.json");
    let mut s = store();
    s.write(&t.store()).unwrap();
    let original = std::fs::metadata(t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    assert!(!registry.last_good());
    assert!(!backup.exists(), "startup must not create a backup");
    assert_eq!(std::fs::metadata(t.store()).unwrap().ino(), original.ino());
    s.write_last_good(&t.store()).unwrap(); // Simulate the admin CLI.
    let saved = std::fs::read(&backup).unwrap();
    let saved_inode = std::fs::metadata(&backup).unwrap().ino();
    s.revoke("client-a", "k1").unwrap();
    s.write(&t.store()).unwrap();
    registry.reload().unwrap();
    assert_eq!(std::fs::read(&backup).unwrap(), saved, "reload must not rewrite the backup");
    assert_eq!(std::fs::metadata(&backup).unwrap().ino(), saved_inode);
    assert!(registry.identify(&hash("fixture-secret"), false).is_none());
    s.write_last_good(&t.store()).unwrap(); // Admin persists the revocation.
    let saved = std::fs::read(&backup).unwrap();
    for missing in [false, true] {
        if missing {
            std::fs::remove_file(t.store()).unwrap();
        } else {
            std::fs::write(t.store(), b"{bad").unwrap();
        }
        let recovered = Registry::open(t.store()).unwrap();
        assert!(recovered.last_good());
        assert!(recovered.identify(&hash("fixture-secret"), false).is_none());
        assert!(recovered.identify(&hash("second-secret"), false).is_some());
        assert_eq!(std::fs::read(&backup).unwrap(), saved);
        assert_eq!(t.store().exists(), !missing, "fallback must not repair the store");
    }
    std::fs::write(&backup, b"{bad").unwrap();
    assert!(Registry::open(t.store()).is_err());
    std::fs::remove_file(&backup).unwrap();
    assert!(Registry::open(t.store()).is_err());
    // An unwritable backup never prevents use of a valid current store.
    std::fs::create_dir(&backup).unwrap();
    s.write(&t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    s.add_hash("second", hash("another-test-key")).unwrap();
    s.write(&t.store()).unwrap();
    assert!(registry.reload().unwrap());
    assert!(registry.identify(&hash("another-test-key"), false).is_some());
}

#[test]
fn reload_reports_each_failure_state_once_and_recovers() {
    let t = Temp::new("clients-reload-once");
    store().write(&t.store()).unwrap();
    let registry = Registry::open(t.store()).unwrap();
    for content in ["{bad", "{different bad"] {
        std::fs::write(t.store(), content).unwrap();
        assert!(registry.reload().is_err());
        for _ in 0..10 {
            assert!(!registry.reload().unwrap());
        }
    }
    std::fs::remove_file(t.store()).unwrap();
    assert!(registry.reload().is_err());
    assert!(!registry.reload().unwrap());
    store().write(&t.store()).unwrap();
    assert!(registry.reload().unwrap());
    std::fs::remove_file(t.store()).unwrap();
    assert!(registry.reload().is_err(), "recovery resets the failure state");
}

#[tokio::test]
async fn health_reports_last_good_only_internally_until_current_store_recovers() {
    let t = Temp::new("clients-health-last-good");
    store().write_last_good(&t.store()).unwrap();
    std::fs::write(t.store(), b"{bad").unwrap();
    let app = Arc::new(
        App::new(tower_grove())
            .with_usage_dir(Some(t.0.join("usage")))
            .unwrap()
            .with_clients(t.store())
            .unwrap(),
    );
    let router = router(app.clone());
    for (key, expected) in [("fixture-secret", Some("last-good")), ("second-secret", None)] {
        let req = Request::get("/v1/health")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap();
        let v = value(router.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(v.get("clientStore").and_then(Value::as_str), expected);
    }
    assert_eq!(request(&router, "route", "fixture-secret", "{}").await.status(), 400);
    store().write(&t.store()).unwrap();
    assert!(app.client_keys().clients().unwrap().reload().unwrap());
    let req = Request::get("/v1/health")
        .header(header::AUTHORIZATION, "Bearer fixture-secret")
        .body(Body::empty())
        .unwrap();
    assert_eq!(value(router.oneshot(req).await.unwrap()).await["clientStore"], "current");
}

// The Grant/Access constructor runs across every identity path before GET dispatch.
#[tokio::test]
async fn access_is_required_and_follows_each_identity_and_plan_reload() {
    struct AccessProbe;
    impl Family for AccessProbe {
        fn mount(self: Arc<Self>, m: &mut Mount) {
            async fn access(Extension(grant): Extension<gates::Grant>) -> &'static str {
                match grant.access() {
                    Access::Public => "public",
                    Access::Internal => "internal",
                }
            }
            m.route(Endpoint::new("/v1/test-access", ROUTING).get(), get(access));
        }
    }
    async fn read(r: &axum::Router, key: &str) -> (StatusCode, String) {
        let mut req = Request::get("/v1/test-access");
        if !key.is_empty() {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let response = r.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        (
            response.status(),
            String::from_utf8(to_bytes(response.into_body(), MAX_BODY).await.unwrap().to_vec()).unwrap(),
        )
    }

    let t = Temp::new("clients-access");
    let mut s = Store::defaults();
    s.add("client-a".into(), "Client A".into(), "internal".into()).unwrap();
    s.add_hash("client-a", hash("store-key")).unwrap();
    s.add("public".into(), "Public".into(), "standard".into()).unwrap();
    s.add_hash("public", hash("public-key")).unwrap();
    s.write(&t.store()).unwrap();
    let app = Arc::new(
        App::new(tower_grove())
            .with_keys(vec!["env-key".into()])
            .with_clients(t.store())
            .unwrap()
            .mount(Arc::new(AccessProbe)),
    );
    let r = router(app.clone());
    for (key, expected) in [("env-key", "internal"), ("store-key", "internal"), ("public-key", "public")] {
        assert_eq!(read(&r, key).await, (StatusCode::OK, expected.into()));
    }
    // A plan reload keeps a store key's access as its plan says.
    s.plans.get_mut("standard").unwrap().burst = Some(9);
    s.write(&t.store()).unwrap();
    app.client_keys().clients().unwrap().reload().unwrap();
    assert_eq!(read(&r, "public-key").await, (StatusCode::OK, "public".into()));
    // A managed identity stays Public, whatever its plan says.
    let forged = clients::Identity::new("acct-0123456789abcdef", Plan::internal()).with_managed(true);
    assert_eq!(Access::new(Some(&forged)), Access::Public);
    for key in ["env-key", "store-key"] {
        assert_eq!(read(&r, key).await, (StatusCode::OK, "internal".into()));
    }
    let legacy = Arc::new(App::new(tower_grove()).with_keys(vec!["legacy-key".into()]).mount(Arc::new(AccessProbe)));
    assert_eq!(read(&router(legacy), "legacy-key").await, (StatusCode::OK, "internal".into()));
    let dev = Arc::new(App::new(tower_grove()).mount(Arc::new(AccessProbe)));
    assert_eq!(read(&router(dev), "").await, (StatusCode::OK, "internal".into()));
}
