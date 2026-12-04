//! Map-independent dock files, snapped to each served map before publication.
//! Readers hold an Arc; parsing and snapping never hold the publication lock.
use super::{App, Map};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sidewinder_core::{
    cost::{Metric, Params},
    search::Snap,
};
use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, RwLock},
    time::Instant,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct File {
    pub built_at: String,
    pub systems: Vec<System>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct System {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_clients")]
    pub clients: Clients,
    #[serde(default)]
    pub credit: String,
    #[serde(default = "default_licence")]
    pub licence: Value,
    pub fetched_at: String,
    pub offers: Vec<String>,
    pub unlock: u32,
    pub dock_time: u32,
    #[serde(default)]
    pub paces: Paces,
    pub docks: Vec<Dock>,
    #[serde(skip)]
    pub dropped: usize,
}

fn default_clients() -> Clients {
    Clients::Public
}

fn default_licence() -> Value {
    json!({})
}

/// Per-system metres per second; old dock snapshots retain the original guesses.
#[derive(Deserialize)]
#[serde(default)]
pub struct Paces {
    pub classic: f64,
    pub electric: f64,
}

impl Default for Paces {
    fn default() -> Self {
        Self {
            classic: 10.0 / 2.237,
            electric: 14.0 / 2.237,
        }
    }
}

impl System {
    /// The system's credit, in the one shape (`credit::item`): `source`
    /// `share:<id>`, its licence's kind (`unknown` where its facts have none),
    /// `url` and `updatedAt`, when it fetched the docks.
    pub(crate) fn credit(&self) -> Value {
        let licence = self.licence["kind"].as_str().filter(|k| !k.is_empty()).unwrap_or("unknown");
        let credit = if self.credit.is_empty() { self.name.as_str() } else { self.credit.as_str() };
        let v = json!({"source": format!("share:{}", self.id), "credit": credit, "licence": licence, "url": self.url, "updatedAt": self.fetched_at});
        sidewinder_core::credit::item(&v).unwrap_or(v)
    }

    pub fn bike_pace(&self, planned: &str, modifiers: Option<f64>) -> f64 {
        let cap = if planned == "electric" { self.paces.electric } else { self.paces.classic };
        modifiers.unwrap_or(cap).min(cap)
    }
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Clients {
    Internal,
    Public,
}

#[derive(Deserialize)]
pub struct Dock {
    pub id: String,
    pub name: String,
    pub at: [f64; 2],
    pub capacity: u32,
    pub rental: std::collections::BTreeMap<String, String>,
    #[serde(skip)]
    pub foot: Option<Snap>,
    #[serde(skip)]
    pub bike: Option<Snap>,
}

pub struct Snapshot {
    pub file: File,
    pub load_ms: f64,
    pub snap_ms: f64,
}

impl Snapshot {
    fn load(path: &Path, map: &Map) -> Result<Self> {
        let start = Instant::now();
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.take(64_000_001).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 64_000_000, "dock file exceeds 64 MB");
        let mut file: File = serde_json::from_slice(&bytes)?;
        ensure!(!file.built_at.is_empty(), "missing build time");
        let mut systems = HashSet::new();
        for s in &file.systems {
            ensure!(!s.id.is_empty() && systems.insert(&s.id), "duplicate or empty system id");
            ensure!(!s.name.is_empty() && !s.fetched_at.is_empty(), "missing system name/time");
            ensure!(s.unlock <= 3600 && s.dock_time <= 3600, "invalid dock times");
            ensure!(
                [s.paces.classic, s.paces.electric].iter().all(|p| p.is_finite() && *p > 0.0 && *p <= 20.0),
                "invalid share paces"
            );
            ensure!(s.licence.is_null() || s.licence.is_object(), "invalid licence field");
            ensure!(
                !s.offers.is_empty() && s.offers.iter().all(|v| matches!(v.as_str(), "classic" | "electric")),
                "invalid offers"
            );
            let mut ids = HashSet::new();
            for d in &s.docks {
                ensure!(!d.id.is_empty() && ids.insert(&d.id), "duplicate or empty dock id");
                ensure!(
                    !d.name.is_empty() && d.capacity > 0 && d.at[0].is_finite() && d.at[1].is_finite() && d.at[0].abs() <= 180.0 && d.at[1].abs() <= 90.0,
                    "invalid dock"
                );
            }
        }
        let snapping = Instant::now();
        let foot = Metric::lazy(map.g, map.model(&Params::builtin("walk-chill", None)?));
        let bike = Metric::lazy(map.g, map.model(&Params::builtin("safer", None)?));
        for s in &mut file.systems {
            s.docks.retain_mut(|d| {
                d.foot = map.snapper.snap(map.g, &foot, d.at, 100.0);
                d.bike = map.snapper.snap(map.g, &bike, d.at, 100.0);
                let keep = d.foot.is_some() && d.bike.is_some();
                s.dropped += usize::from(!keep);
                keep
            });
        }
        Ok(Self {
            file,
            load_ms: start.elapsed().as_secs_f64() * 1000.0,
            snap_ms: snapping.elapsed().as_secs_f64() * 1000.0,
        })
    }

    fn health(&self, region: &str, internal: bool) -> Value {
        json!({"region":region, "builtAt":self.file.built_at, "systems":self.file.systems.iter().filter(|s| internal || s.clients == Clients::Public).map(|s| json!({"id":s.id,"name":s.name,"docks":s.docks.len(),"dropped":s.dropped,"updatedAt":s.fetched_at})).collect::<Vec<_>>()})
    }
}

#[derive(PartialEq, Eq)]
struct Ident(PathBuf, u64, u64, u64, i64, i64);
fn ident(path: &Path) -> Result<Ident> {
    use std::os::unix::fs::MetadataExt;
    let real = std::fs::canonicalize(path)?;
    let m = std::fs::metadata(&real)?;
    Ok(Ident(real, m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

struct Slot {
    path: PathBuf,
    map: usize,
    seen: Mutex<Option<Ident>>,
    current: RwLock<Option<Arc<Snapshot>>>,
}
impl Slot {
    fn refresh(&self, map: &Map) {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(id) = ident(&self.path) else { return };
        if seen.as_ref() == Some(&id) {
            return;
        }
        match Snapshot::load(&self.path, map) {
            Ok(s) => {
                // Don't publish a file replaced while we read it; retry next tick.
                if ident(&self.path).ok().as_ref() != Some(&id) {
                    return;
                }
                eprintln!(
                    "share {}: {} docks, {} dropped; load {:.2} ms, snap {:.2} ms",
                    map.region,
                    s.file.systems.iter().map(|s| s.docks.len()).sum::<usize>(),
                    s.file.systems.iter().map(|s| s.dropped).sum::<usize>(),
                    s.load_ms,
                    s.snap_ms
                );
                let old = self.current.write().unwrap_or_else(PoisonError::into_inner).replace(Arc::new(s));
                drop(old); // Free a retired generation after releasing the publication lock.
            }
            Err(e) => {
                let state = if self.current.read().unwrap_or_else(PoisonError::into_inner).is_some() {
                    "keeping last good snapshot"
                } else {
                    "no snapshot yet"
                };
                eprintln!("share {}: invalid dock file {}: {e:#}; {state}", map.region, self.path.display());
            }
        }
        *seen = Some(id);
    }
}

pub struct Share {
    slots: Vec<Slot>,
}
impl Share {
    pub(crate) fn snapshot(&self, map: usize) -> Option<Arc<Snapshot>> {
        self.slots
            .iter()
            .find(|s| s.map == map)?
            .current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    fn open(paths: Vec<PathBuf>, maps: &[Map]) -> Result<Self> {
        let mut slots = Vec::new();
        let mut assigned = HashSet::new();
        for path in paths {
            ensure!(path.exists(), "share: no such path: {}", path.display());
            let entries = if path.is_dir() {
                maps.iter()
                    .enumerate()
                    .map(|(i, m)| (i, path.join(&m.region).join("current.share.json")))
                    .collect()
            } else {
                let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("").trim_end_matches(".share.json");
                let parent = path.parent().and_then(|p| p.file_name()).and_then(|v| v.to_str());
                let index = if maps.len() == 1 {
                    Some(0)
                } else {
                    maps.iter()
                        .position(|m| m.region == name || (name == "current" && parent == Some(m.region.as_str())))
                };
                vec![(index.ok_or_else(|| anyhow::anyhow!("share file must name a served region"))?, path)]
            };
            for (map, path) in entries {
                ensure!(assigned.insert(map), "more than one share file for a map");
                slots.push(Slot {
                    path,
                    map,
                    seen: Mutex::new(None),
                    current: RwLock::new(None),
                });
            }
        }
        let share = Self { slots };
        share.refresh(maps);
        Ok(share)
    }
    fn refresh(&self, maps: &[Map]) {
        for slot in &self.slots {
            slot.refresh(&maps[slot.map]);
        }
    }
}

impl App {
    /// Repeatable regional files, or DIR/<region>/current.share.json.
    pub fn with_share(mut self, paths: Vec<PathBuf>) -> Result<Self> {
        if !paths.is_empty() {
            self.share = Some(Share::open(paths, &self.maps)?);
        }
        Ok(self)
    }
}

/// `share`, each region's systems, wherever bike share is on.
pub(crate) fn health(app: &App, internal: bool, blocks: &mut crate::health::Blocks) {
    let Some(share) = &app.share else { return };
    let list: Vec<_> = share
        .slots
        .iter()
        .map(|slot| {
            let snapshot = slot.current.read().unwrap_or_else(PoisonError::into_inner).clone();
            match snapshot {
                Some(s) => s.health(&app.maps[slot.map].region, internal),
                None => json!({"region":app.maps[slot.map].region,"systems":[]}),
            }
        })
        .collect();
    blocks.push(crate::health::Place::Share, "share", serde_json::to_vec(&list).expect("share health"));
}

pub(crate) fn upkeep(app: Arc<App>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if app.share.is_none() {
            return;
        }
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            tick.tick().await;
            let app = app.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || {
                if let Some(s) = &app.share {
                    s.refresh(&app.maps);
                }
            })
            .await
            {
                eprintln!("share: refresh task failed: {e}");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support;
    use axum::body::Bytes;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    fn map() -> Map {
        let points: Vec<_> = (0..221).map(|x| [x * 1000, 0]).collect();
        let mut n = support::Network::new(&points);
        for i in 0..220 {
            n.edge(i, i + 1);
        }
        Map::new(Box::leak(Box::new(n.build())))
    }
    fn file() -> Value {
        json!({"builtAt":"2026-11-09T00:00:00Z","systems":[{
            "id":"test","name":"Test","url":"https://example.org", "clients":"internal", "credit":"Test", "licence":{"link":"https://example.org/terms"},
            "fetchedAt":"2026-11-09T00:00:00Z","offers":["classic"],"unlock":120,"dockTime":60,
            "docks":[{"id":"stable-id","name":"Dock","at":[0.005,0],"capacity":10,"rental":{}},
                     {"id":"off-map","name":"Far","at":[40,40],"capacity":10,"rental":{}}]}]})
    }
    #[test]
    fn system_paces_default_override_and_rider_cap() {
        let old: File = serde_json::from_value(file()).unwrap();
        let s = &old.systems[0];
        assert_eq!(s.bike_pace("classic", None), 10.0 / 2.237);
        assert_eq!(s.bike_pace("electric", None), 14.0 / 2.237);
        let mut value = file();
        value["systems"][0]["paces"] = json!({"classic":3.46,"electric":4.93});
        let new: File = serde_json::from_value(value).unwrap();
        let s = &new.systems[0];
        assert_eq!(s.bike_pace("classic", Some(8.0)), 3.46);
        assert_eq!(s.bike_pace("electric", None), 4.93);
        assert_eq!(s.bike_pace("electric", Some(3.0)), 3.0);
        let partial: Paces = serde_json::from_value(json!({"classic": 3.0})).unwrap();
        assert_eq!(partial.classic, 3.0);
        assert_eq!(partial.electric, 14.0 / 2.237);
    }

    fn temp() -> PathBuf {
        let path = std::env::temp_dir().join(format!("share-{}-{}", std::process::id(), getrandom::u64().unwrap()));
        std::fs::create_dir(&path).unwrap();
        path
    }
    async fn request(app: Arc<App>) -> Bytes {
        let res = super::super::router(app)
            .oneshot(Request::get("/v1/health?coverage=0").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        to_bytes(res.into_body(), usize::MAX).await.unwrap()
    }
    #[tokio::test]
    async fn reload_drops_unsnappable_preserves_ids_and_policy_and_keeps_broken_old() {
        let dir = temp();
        let path = dir.join("current.share.json");
        std::fs::write(dir.join("one"), file().to_string()).unwrap();
        std::os::unix::fs::symlink("one", &path).unwrap();
        let app = Arc::new(App::of(map()).with_share(vec![path.clone()]).unwrap());
        let slot = &app.share.as_ref().unwrap().slots[0];
        let old = slot.current.read().unwrap().clone().unwrap();
        assert_eq!(old.file.systems[0].dropped, 1);
        assert_eq!(old.file.systems[0].docks.len(), 1);
        assert_eq!(old.file.systems[0].clients, Clients::Internal);
        assert!(old.file.systems[0].licence.is_object());
        let mut next = file();
        next["systems"][0]["docks"][0]["name"] = json!("Renamed");
        std::fs::write(dir.join("two"), next.to_string()).unwrap();
        std::os::unix::fs::symlink("two", dir.join("next")).unwrap();
        std::fs::rename(dir.join("next"), &path).unwrap();
        let reload_app = app.clone();
        let task = tokio::task::spawn_blocking(move || reload_app.share.as_ref().unwrap().refresh(&reload_app.maps));
        for _ in 0..50 {
            let body = request(app.clone()).await;
            assert!(serde_json::from_slice::<Value>(&body).unwrap()["share"].is_array());
        }
        task.await.unwrap();
        let new = slot.current.read().unwrap().clone().unwrap();
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(old.file.systems[0].docks[0].id, new.file.systems[0].docks[0].id);
        assert_eq!(old.file.systems[0].docks[0].name, "Dock");
        assert_eq!(new.file.systems[0].docks[0].name, "Renamed");
        std::fs::write(dir.join("two"), b"broken").unwrap();
        slot.refresh(&app.maps[0]);
        assert!(Arc::ptr_eq(&new, slot.current.read().unwrap().as_ref().unwrap()));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn health_only_serializes_public_systems() {
        let dir = temp();
        let path = dir.join("test.json");
        let mut body = file();
        body["systems"][0]["name"] = json!("Secret name");
        body["systems"][0]["fetchedAt"] = json!("2026-11-08T01:02:03Z");
        let mut public = body["systems"][0].clone();
        public["id"] = json!("public");
        public["name"] = json!("Public name");
        public["clients"] = json!("public");
        public["licence"] = json!({"kind":"test","checked":"2026-11-09","by":"test"});
        public["fetchedAt"] = json!("2026-11-09T00:00:00Z");
        body["systems"].as_array_mut().unwrap().push(public);
        std::fs::write(&path, body.to_string()).unwrap();
        let app = Arc::new(App::of(map()).with_share(vec![path]).unwrap());
        let mut store = crate::clients::Store::defaults();
        for (id, plan, key) in [("internal", "internal", "internal-test"), ("public", "standard", "public-test")] {
            store.add(id.into(), id.into(), plan.into()).unwrap();
            store.add_hash(id, crate::clients::hash(key)).unwrap();
        }
        let store_path = dir.join("clients.json");
        store.write(&store_path).unwrap();
        let app = Arc::new(Arc::try_unwrap(app).ok().unwrap().with_clients(store_path).unwrap());
        let res = crate::router(app.clone())
            .oneshot(
                Request::get("/v1/health?coverage=0")
                    .header("authorization", "Bearer internal-test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let internal: Value = serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        let systems = internal["share"][0]["systems"].as_array().unwrap();
        assert_eq!(systems.len(), 2);
        assert_eq!(systems[0]["id"], "test");
        assert_eq!(systems[0]["docks"], 1);
        assert_eq!(systems[0]["dropped"], 1);
        assert_eq!(systems[0]["updatedAt"], "2026-11-08T01:02:03Z");
        let res = crate::router(app.clone())
            .oneshot(
                Request::get("/v1/health?coverage=0")
                    .header("authorization", "Bearer public-test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let public: Value = serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(public["share"][0]["systems"].as_array().unwrap().len(), 1);
        assert_eq!(public["share"][0]["systems"][0]["id"], "public");
        let bytes = request(app).await;
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(answer["share"][0]["systems"].as_array().unwrap().len(), 1);
        assert_eq!(answer["share"][0]["systems"][0]["id"], "public");
        assert!(!String::from_utf8_lossy(&bytes).contains("Secret name"));
        assert!(!String::from_utf8_lossy(&bytes).contains("2026-11-08T01:02:03Z"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn journey_shortlists_request_placements_not_cached_foot_snaps() {
        let dir = temp();
        let path = dir.join("test.json");
        let mut body = file();
        body["systems"][0]["docks"] = json!([
            {"id":"from","name":"From","at":[0.002,0],"capacity":10,"rental":{}},
            {"id":"to","name":"To","at":[0.020,0],"capacity":10,"rental":{}}
        ]);
        std::fs::write(&path, body.to_string()).unwrap();
        let app = App::of(map()).with_share(vec![path]).unwrap();
        let slot = &app.share.as_ref().unwrap().slots[0];
        {
            let mut snapshot = slot.current.write().unwrap();
            let snapshot = Arc::get_mut(snapshot.as_mut().unwrap()).unwrap();
            // A default snap need not be the request's snap. Neither default
            // endpoint here can seed the original 10-minute shortlist.
            let params = app.builtin("walk", "chill");
            let metric = app.maps[0].metric(&params);
            let far = app.maps[0].snap_point(&metric, [0.011, 0.0]).unwrap();
            for dock in &mut snapshot.file.systems[0].docks {
                dock.foot = Some(far);
            }
        }
        let body = crate::journey::read(
            json!({"from":[0.001,0],"to":[0.021,0],
            "modes":["share"],"sides":false}),
            None,
        )
        .unwrap();
        let answer = app.share_journey::<false>(&body, &sidewinder_core::search::SearchControl::request()).unwrap();
        assert_eq!(answer["options"][0]["legs"][1]["from"]["dock"]["id"], "from");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn disabled_health_bytes_are_unchanged() {
        let app = Arc::new(App::of(map()));
        let expected = app.health_cache().public_body(false, false);
        assert_eq!(request(app.clone()).await, expected);
        let original = Bytes::from_static(b"{\"arbitrary\": true}");
        let mut blocks = crate::health::Blocks::default();
        health(&app, false, &mut blocks);
        assert_eq!(blocks.render(original.clone()), original);
    }

    #[test]
    fn directory_binds_each_file_to_its_map_and_rejects_ambiguous_files() {
        let dir = temp();
        let maps = vec![map()];
        std::fs::create_dir(dir.join(&maps[0].region)).unwrap();
        let path = dir.join(&maps[0].region).join("current.share.json");
        std::fs::write(&path, file().to_string()).unwrap();
        let share = Share::open(vec![dir.clone()], &maps).unwrap();
        assert!(share.slots[0].current.read().unwrap().is_some());
        assert!(Share::open(vec![dir.clone(), path], &maps).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn disabled_upkeep_finishes() {
        upkeep(Arc::new(App::of(map()))).await.unwrap();
    }

    #[test]
    fn missing_path_fails_and_invalid_health_bytes_are_unchanged() {
        let dir = temp();
        let missing = dir.join("missing");
        let error = Share::open(vec![missing], &[map()]).err().unwrap();
        assert!(error.to_string().contains("no such path"));
        let app = App::of(map()).with_share(vec![dir.clone()]).unwrap();
        for body in [Bytes::new(), Bytes::from_static(b"not json")] {
            let mut blocks = crate::health::Blocks::default();
            health(&app, false, &mut blocks);
            assert_eq!(blocks.render(body.clone()), body);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refresh_recovers_after_seen_lock_is_poisoned() {
        let dir = temp();
        let path = dir.join("current.share.json");
        std::fs::write(&path, file().to_string()).unwrap();
        let app = App::of(map()).with_share(vec![path]).unwrap();
        let slot = &app.share.as_ref().unwrap().slots[0];
        let _ = std::panic::catch_unwind(|| {
            let mut seen = slot.seen.lock().unwrap();
            *seen = None;
            panic!("simulated snapping panic");
        });
        let old = slot.current.read().unwrap().clone().unwrap();
        slot.refresh(&app.maps[0]);
        assert!(!Arc::ptr_eq(&old, slot.current.read().unwrap().as_ref().unwrap()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Plain self-hosted share JSON works without commercial-review fields
    /// (`clients`, `url`, `credit`, `licence`), while explicit `"clients": "internal"`
    /// stays restricted, and journey attribution omits Copernicus DEM on
    /// elevation-free maps.
    #[tokio::test]
    async fn self_hosted_plain_share_file_loads_and_gates_elevation_credit() {
        let dir = temp();
        let path = dir.join("plain.share.json");
        let plain = json!({
            "builtAt": "2026-11-09T00:00:00Z",
            "systems": [
                {
                    "id": "city-bikes",
                    "name": "City Bikes",
                    "fetchedAt": "2026-11-09T00:00:00Z",
                    "offers": ["classic"],
                    "unlock": 120,
                    "dockTime": 60,
                    "docks": [
                        {"id": "from", "name": "From", "at": [0.002, 0], "capacity": 10, "rental": {}},
                        {"id": "to", "name": "To", "at": [0.020, 0], "capacity": 10, "rental": {}}
                    ]
                },
                {
                    "id": "internal-fleet",
                    "name": "Internal Fleet",
                    "clients": "internal",
                    "fetchedAt": "2026-11-09T00:00:00Z",
                    "offers": ["classic"],
                    "unlock": 120,
                    "dockTime": 60,
                    "docks": [
                        {"id": "i1", "name": "I1", "at": [0.002, 0], "capacity": 10, "rental": {}},
                        {"id": "i2", "name": "I2", "at": [0.020, 0], "capacity": 10, "rental": {}}
                    ]
                }
            ]
        });
        std::fs::write(&path, plain.to_string()).unwrap();

        let mut store = crate::clients::Store::defaults();
        store.add("public".into(), "Public".into(), "standard".into()).unwrap();
        store.add_hash("public", crate::clients::hash("public-key")).unwrap();
        let store_path = dir.join("clients.json");
        store.write(&store_path).unwrap();

        let flat_map = map();
        let flat_app = Arc::new(
            App::of(flat_map)
                .with_share(vec![path.clone()])
                .unwrap()
                .with_clients(store_path.clone())
                .unwrap(),
        );
        // Public health shows plain self-hosted system and hides explicit internal one.
        let health_bytes = request(flat_app.clone()).await;
        let health: Value = serde_json::from_slice(&health_bytes).unwrap();
        let systems = health["share"][0]["systems"].as_array().unwrap();
        assert_eq!(systems.len(), 1);
        assert_eq!(systems[0]["id"], "city-bikes");

        // Public journey succeeds using plain self-hosted system, credits name as fallback,
        // and omits copernicus-dem on an elevation-free map.
        let journey_body = json!({"from": [0.001, 0], "to": [0.021, 0], "modes": ["share"], "sides": false}).to_string();
        let res = crate::router(flat_app)
            .oneshot(
                Request::post("/v1/journey")
                    .header("authorization", "Bearer public-key")
                    .header("content-type", "application/json")
                    .body(Body::from(journey_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let flat_answer: Value = serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        let flat_sources: Vec<_> = flat_answer["attribution"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["source"].as_str().unwrap())
            .collect();
        assert_eq!(flat_sources, ["osm", "share:city-bikes"], "{flat_answer}");
        assert_eq!(flat_answer["attribution"][1]["credit"], "City Bikes");

        // On a DEM-equipped map, share journey emits copernicus-dem alongside osm and share.
        let base_g = map().g;
        let mut dem_meta = base_g.meta();
        dem_meta["elevation"] = json!("Copernicus GLO-30");
        let dem_g: &'static sidewinder_core::graph::Graph = Box::leak(Box::new(sidewinder_core::graph::Graph {
            meta: Box::leak(serde_json::to_vec(&dem_meta).unwrap().into_boxed_slice()),
            car_exit_index: Box::leak(Box::new(std::sync::OnceLock::new())),
            rider_area_bits: Box::leak(Box::new(std::sync::OnceLock::new())),
            ..*base_g
        }));
        let dem_app = Arc::new(App::of(Map::new(dem_g)).with_share(vec![path]).unwrap().with_clients(store_path).unwrap());
        let res = crate::router(dem_app)
            .oneshot(
                Request::post("/v1/journey")
                    .header("authorization", "Bearer public-key")
                    .header("content-type", "application/json")
                    .body(Body::from(journey_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let dem_answer: Value = serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        let dem_sources: Vec<_> = dem_answer["attribution"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["source"].as_str().unwrap())
            .collect();
        assert_eq!(dem_sources, ["osm", "copernicus-dem", "share:city-bikes"], "{dem_answer}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Offline release measurement, explicitly invoked; no shared data is written.
    #[tokio::test]
    #[ignore = "set SHARE_BENCH_GRAPH and SHARE_BENCH_DIR"]
    async fn reload_measurement() {
        let graph_path = PathBuf::from(std::env::var("SHARE_BENCH_GRAPH").expect("SHARE_BENCH_GRAPH"));
        let bench_dir = PathBuf::from(std::env::var("SHARE_BENCH_DIR").expect("SHARE_BENCH_DIR"));
        let g = sidewinder_core::graph::load(&graph_path).unwrap();
        let map = Map::new(Box::leak(Box::new(g)));
        for name in ["small.share.json", "large.share.json"] {
            let s = Snapshot::load(&bench_dir.join(name), &map).unwrap();
            eprintln!(
                "MEASURE {name}: load {:.3} ms snap {:.3} ms kept {} dropped {}",
                s.load_ms,
                s.snap_ms,
                s.file.systems[0].docks.len(),
                s.file.systems[0].dropped
            );
        }
        let dir = temp();
        let path = dir.join("current.share.json");
        std::fs::copy(bench_dir.join("small.share.json"), &path).unwrap();
        let app = Arc::new(App::of(map).with_share(vec![path.clone()]).unwrap());
        let _ = request(app.clone()).await;
        std::fs::copy(bench_dir.join("large.share.json"), &path).unwrap();
        let reload_app = app.clone();
        let start = Instant::now();
        let task = tokio::task::spawn_blocking(move || reload_app.share.as_ref().unwrap().refresh(&reload_app.maps));
        let mut latencies = Vec::new();
        while !task.is_finished() {
            let at = Instant::now();
            let _ = request(app.clone()).await;
            latencies.push(at.elapsed().as_secs_f64() * 1000.0);
            tokio::task::yield_now().await;
        }
        task.await.unwrap();
        latencies.sort_by(f64::total_cmp);
        eprintln!(
            "MEASURE reload under health requests: {:.3} ms; {} requests; p50 {:.3} ms p95 {:.3} ms max {:.3} ms",
            start.elapsed().as_secs_f64() * 1000.0,
            latencies.len(),
            latencies[latencies.len() / 2],
            latencies[latencies.len() * 95 / 100],
            latencies.last().unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
