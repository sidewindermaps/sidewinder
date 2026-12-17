//! Client credentials and plans. No plaintext credential is persisted.
use crate::admission::{KEY_BYTES, Keys, PaddedKey, Presented, Who};
use crate::health::{Blocks, Place};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

// Nullable fields are required too; omission is usually a configuration typo.
fn required_option<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> std::result::Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

/// What a plan does past its monthly limit. Only set programmatically by a
/// custom `Keys` implementation: store and environment plans carry none and
/// are never checked against a month.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverMonthly {
    /// 429 `monthly_limit` until 00:00 UTC on the 1st.
    Refuse,
    /// Counted, never refused.
    Allow,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    #[serde(deserialize_with = "required_option")]
    pub requests_per_second: Option<u32>,
    #[serde(deserialize_with = "required_option")]
    pub burst: Option<u32>,
    #[serde(deserialize_with = "required_option")]
    pub daily_requests: Option<u64>,
    /// Requests a calendar month (UTC). Optional and left out when null, so a
    /// store without it loads and an older binary reads a store we wrote.
    /// Enforced only with `over_monthly`, which only custom plans set: a store
    /// plan's value is read and kept, never checked, and nothing writes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_requests: Option<u64>,
    #[serde(deserialize_with = "required_option")]
    pub concurrent: Option<u32>,
    pub internal: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub driving: bool,
    /// A tier's rule past `monthly_requests`; None for the store's plans.
    /// Never read from or written to the store.
    #[serde(skip)]
    pub over_monthly: Option<OverMonthly>,
}
fn is_false(value: &bool) -> bool {
    !value
}

impl Plan {
    pub fn internal() -> Self {
        Self {
            requests_per_second: None,
            burst: None,
            daily_requests: None,
            monthly_requests: None,
            concurrent: None,
            internal: true,
            driving: false,
            over_monthly: None,
        }
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub id: String,
    pub sha256: String,
    pub created: String,
    #[serde(deserialize_with = "required_option")]
    pub revoked: Option<String>,
    /// Allowed browser origins for this key; empty/omitted means a server key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_origins: Vec<String>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    pub id: String,
    pub name: String,
    pub plan: String,
    pub keys: Vec<Key>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Store {
    pub version: u32,
    pub plans: BTreeMap<String, Plan>,
    pub clients: Vec<Client>,
}
/// Who a key is: its usage id (`"env"`, a store client id, or an external
/// managed account id), its plan, its access level, whether it may drive,
/// whether it belongs to the managed-key shard in the usage meter, its
/// allowed browser origins, and opaque extension data for custom `Keys`
/// implementations.
#[derive(Clone)]
pub struct Identity {
    pub id: String,
    pub plan: Plan,
    pub access: Access,
    /// Internal, a store plan with `driving`, or a custom plan that allows driving.
    pub drives: bool,
    /// Whether this identity belongs to the separate bounded managed-key shard
    /// in the usage meter. Managed identities always have `Access::Public`.
    pub managed: bool,
    /// Allowed browser origins for this key (empty = server key).
    pub allowed_origins: Arc<[String]>,
    pub ext: Option<Arc<dyn std::any::Any + Send + Sync>>,
}
impl Identity {
    pub fn new(id: impl Into<String>, plan: Plan) -> Identity {
        Identity::with_ext(id, plan, None)
    }
    /// Constructs an identity from its id, plan, and optional extension data.
    /// Non-internal plans receive `Access::Public`.
    pub fn with_ext(id: impl Into<String>, plan: Plan, ext: Option<Arc<dyn std::any::Any + Send + Sync>>) -> Identity {
        let id = id.into();
        let access = if plan.internal { Access::Internal } else { Access::Public };
        let drives = plan.internal || plan.driving;
        Identity {
            id,
            plan,
            access,
            drives,
            managed: false,
            allowed_origins: Arc::from([]),
            ext,
        }
    }
    /// Marks this identity as belonging to the separate managed-key shard.
    /// Managed identities are always `Access::Public`.
    pub fn with_managed(mut self, managed: bool) -> Identity {
        self.managed = managed;
        if managed {
            self.access = Access::Public;
        }
        self
    }
    /// Sets the allowed browser origins for this identity (empty = server key).
    pub fn with_origins(mut self, allowed_origins: Arc<[String]>) -> Identity {
        self.allowed_origins = allowed_origins;
        self
    }
}
/// Source entitlement, fixed by authentication for every keyed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Public,
    Internal,
}
impl Access {
    /// All identity paths meet here. No identity means a keyless dev server;
    /// on keyed servers, require_key uses `Grant::public` for anonymous
    /// `optional_key` requests and rejects all other missing identities.
    pub fn new(identity: Option<&Identity>) -> Self {
        identity.map_or(Self::Internal, |i| i.access)
    }
}
fn identifier(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
pub fn hash(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}
impl Store {
    pub fn defaults() -> Self {
        let mut plans = BTreeMap::from([("internal".into(), Plan::internal())]);
        for (name, rate, burst, daily, concurrent) in [("standard", 10, 20, 50_000, 4), ("trial", 2, 5, 1000, 2), ("demo", 1, 3, 5000, 2)] {
            plans.insert(
                name.into(),
                Plan {
                    requests_per_second: Some(rate),
                    burst: Some(burst),
                    daily_requests: Some(daily),
                    monthly_requests: None,
                    concurrent: Some(concurrent),
                    internal: false,
                    driving: false,
                    over_monthly: None,
                },
            );
        }
        Self {
            version: 1,
            plans,
            clients: vec![],
        }
    }
    pub fn read(path: &Path) -> Result<Self> {
        // Serde diagnostics can quote input, including an accidentally pasted key.
        // Report only a fixed error; never echo the file's contents into logs.
        let bytes = fs::read(path).context("Cannot read client store")?;
        let store: Self = serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid client store JSON or fields"))?;
        store.validate()?;
        Ok(store)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.version == 1, "Unsupported client store version");
        ensure!(self.plans.contains_key("internal"), "Missing internal plan for environment credentials");
        for (id, p) in &self.plans {
            ensure!(identifier(id), "Invalid plan id");
            ensure!(p.requests_per_second.is_some() == p.burst.is_some(), "Rate and burst must both be set or null");
            ensure!(p.requests_per_second != Some(0) && p.burst != Some(0), "Rate and burst must be positive");
            ensure!(p.concurrent != Some(0), "Concurrency must be positive or null");
        }
        let mut clients = HashSet::new();
        let mut hashes = HashSet::new();
        for c in &self.clients {
            ensure!(
                identifier(&c.id) && !matches!(c.id.as_str(), "env" | "_unauthenticated"),
                "Invalid or reserved client id"
            );
            ensure!(clients.insert(&c.id), "Duplicate client id");
            ensure!(!c.name.is_empty() && !c.name.chars().any(char::is_control), "Invalid client name");
            ensure!(self.plans.contains_key(&c.plan), "Unknown plan");
            let mut ids = HashSet::new();
            for k in &c.keys {
                ensure!(identifier(&k.id) && ids.insert(&k.id), "Invalid or duplicate key id");
                ensure!(
                    k.sha256.len() == 64 && k.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                    "Invalid key hash"
                );
                ensure!(hashes.insert(&k.sha256), "Duplicate key hash");
                ensure!(
                    crate::usage::valid_day(&k.created) && k.revoked.as_ref().is_none_or(|s| crate::usage::valid_day(s)),
                    "Invalid key date"
                );
                ensure!(k.allowed_origins.len() <= crate::origins::MAX_ORIGINS, "Too many allowed origins");
                let mut origins = HashSet::new();
                for o in &k.allowed_origins {
                    ensure!(crate::origins::is_valid_allowed(o) && origins.insert(o), "Invalid or duplicate allowed origin");
                }
            }
        }
        Ok(())
    }
    pub fn add(&mut self, id: String, name: String, plan: String) -> Result<()> {
        self.clients.push(Client { id, name, plan, keys: vec![] });
        self.validate()
    }
    pub fn add_hash(&mut self, client: &str, sha256: String) -> Result<String> {
        self.add_hash_with_origins(client, sha256, Vec::new())
    }
    pub fn add_hash_with_origins(&mut self, client: &str, sha256: String, allowed_origins: Vec<String>) -> Result<String> {
        let c = self.clients.iter_mut().find(|c| c.id == client).context("Unknown client")?;
        let mut n = 1;
        while c.keys.iter().any(|k| k.id == format!("k{n}")) {
            n += 1;
        }
        let id = format!("k{n}");
        c.keys.push(Key {
            id: id.clone(),
            sha256,
            created: crate::usage::today(),
            revoked: None,
            allowed_origins,
        });
        self.validate()?;
        Ok(id)
    }
    pub fn set_origins(&mut self, client: &str, key: &str, allowed_origins: Vec<String>) -> Result<()> {
        let c = self.clients.iter_mut().find(|c| c.id == client).context("Unknown client")?;
        let k = c.keys.iter_mut().find(|k| k.id == key).context("Unknown key id")?;
        k.allowed_origins = allowed_origins;
        self.validate()
    }
    pub fn revoke(&mut self, client: &str, key: &str) -> Result<()> {
        let c = self.clients.iter_mut().find(|c| c.id == client).context("Unknown client")?;
        let k = c.keys.iter_mut().find(|k| k.id == key).context("Unknown key id")?;
        k.revoked.get_or_insert_with(crate::usage::today);
        Ok(())
    }
    pub fn import_env(&mut self, client: &str, plan: &str, path: &Path) -> Result<()> {
        let text = fs::read_to_string(path).context("Cannot read environment file")?;
        let value = |name: &str| {
            text.lines()
                .map(str::trim)
                .filter_map(|line| line.strip_prefix(name))
                .next_back()
                .map(|v| v.trim().trim_matches(['\'', '"']))
        };
        let keys = parse_api_keys(value("SIDEWINDER_API_KEYS=").context("SIDEWINDER_API_KEYS is absent")?)?;
        if let Some(c) = self.clients.iter().find(|c| c.id == client) {
            ensure!(c.plan == plan, "Existing client has another plan");
        } else {
            self.add(client.into(), client.into(), plan.into())?;
        }
        for key in keys {
            let digest = hash(&key);
            if self.clients.iter().any(|c| c.id == client && c.keys.iter().any(|k| k.sha256 == digest)) {
                continue;
            }
            self.add_hash(client, digest)?;
        }
        self.validate()
    }
    pub fn listing(&self) -> String {
        let mut out = String::from("CLIENT\tNAME\tPLAN\tKEY\tHASH\tCREATED\tREVOKED\tORIGINS\n");
        for c in &self.clients {
            out.push_str(&format!("{}\t{}\t{}\t-\t-\t-\t-\t-\n", c.id, c.name, c.plan));
            for k in &c.keys {
                let origins = if k.allowed_origins.is_empty() {
                    "-".to_string()
                } else {
                    k.allowed_origins.join(",")
                };
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                    c.id,
                    c.name,
                    c.plan,
                    k.id,
                    &k.sha256[..8],
                    k.created,
                    k.revoked.as_deref().unwrap_or("-"),
                    origins
                ));
            }
        }
        out
    }
    /// Admin CLI only: save the validated recovery copy beside the store.
    /// The caller holds the store edit lock and runs as root in production.
    pub fn write_last_good(&self, path: &Path) -> Result<()> {
        self.validate()?;
        atomic_write_options(
            &path.with_file_name("clients.last-good.json"),
            &serde_json::to_vec_pretty(self)?,
            0o640,
            false,
            true,
        )
    }
    /// Public limit export; contains no clients, hashes or privileged flags.
    pub fn write_plans(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let plans: BTreeMap<_, _> = self.plans.iter().filter(|(name, p)| name.as_str() != "internal" && !p.internal).map(|(name, p)| {
            (name, serde_json::json!({"requests_per_second": p.requests_per_second, "burst": p.burst, "daily_requests": p.daily_requests, "concurrent": p.concurrent}))
        }).collect();
        atomic_write_options(&path.with_file_name("plans.json"), &serde_json::to_vec_pretty(&plans)?, 0o644, false, true)
    }
    pub fn write(&self, path: &Path) -> Result<()> {
        self.validate()?;
        atomic_write(path, &serde_json::to_vec_pretty(self)?, 0o640, true)
    }
}

/// Unique temp in the same directory, fsync before rename, then fsync the directory.
/// Existing store owner and mode survive rotation; initial creation inherits
/// the parent directory's group.
pub fn atomic_write(path: &Path, bytes: &[u8], mode: u32, preserve: bool) -> Result<()> {
    atomic_write_options(path, bytes, mode, preserve, preserve)
}

fn atomic_write_options(path: &Path, bytes: &[u8], mode: u32, preserve: bool, admin: bool) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let old = fs::symlink_metadata(path).ok();
    ensure!(
        old.as_ref().is_none_or(|m| m.is_file() && !m.file_type().is_symlink()),
        "Destination must be a regular file"
    );
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|_| anyhow::anyhow!("Random source failed"))?;
    let temp = parent.join(format!(".sidewinder-{:032x}.tmp", u128::from_ne_bytes(random)));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        if admin {
            let previous = old.as_ref().filter(|_| preserve);
            let metadata = previous.cloned().unwrap_or(fs::metadata(parent)?);
            use std::os::fd::AsRawFd;
            let uid = if previous.is_some() { metadata.uid() } else { libc::uid_t::MAX };
            let gid = metadata.gid();
            // SAFETY: `file` is a valid open descriptor owned by this function,
            // and `uid`/`gid` are valid ids (`uid_t::MAX` leaves uid unchanged).
            // Unprivileged callers (e.g. non-root CLI commands in /tmp or another
            // user's group) may get EPERM when matching group ownership; ignore
            // EPERM when non-root while still failing for real errors or root.
            if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0 {
                let err = std::io::Error::last_os_error();
                // SAFETY: `geteuid` takes no pointers and always succeeds with the caller's effective UID.
                let is_root = unsafe { libc::geteuid() } == 0;
                if is_root || err.raw_os_error() != Some(libc::EPERM) {
                    return Err(err.into());
                }
            }
        }
        file.set_permissions(fs::Permissions::from_mode(if preserve {
            old.as_ref().map_or(mode, |m| m.mode() & 0o777)
        } else {
            mode
        }))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn new_key() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("Random source failed"))?;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::from("sw_");
    let mut bits = 0u32;
    let mut available = 0;
    for b in bytes {
        bits = (bits << 8) | u32::from(b);
        available += 8;
        while available >= 6 {
            available -= 6;
            out.push(ALPHABET[((bits >> available) & 63) as usize] as char);
        }
    }
    if available > 0 {
        out.push(ALPHABET[((bits << (6 - available)) & 63) as usize] as char);
    }
    Ok(out)
}

/// Shared key-list syntax for the CLI's environment and offline import.
pub fn parse_api_keys(value: &str) -> Result<Vec<String>> {
    let keys: Vec<String> = value.split(',').map(str::trim).filter(|k| !k.is_empty()).map(str::to_owned).collect();
    ensure!(!keys.is_empty(), "Configured API keys contain no nonempty keys (SIDEWINDER_API_KEYS).");
    ensure!(keys.iter().all(|k| k.len() <= 1024), "Configured API keys must be at most 1024 bytes.");
    Ok(keys)
}

struct Loaded {
    env_plan: Plan,
    keys: HashMap<String, Option<Identity>>,
    last_good: bool,
    plans: BTreeMap<String, Plan>,
}
impl Loaded {
    fn from_store(store: Store, last_good: bool) -> Self {
        let mut keys = HashMap::new();
        for c in store.clients {
            for k in c.keys {
                let origins: Arc<[String]> = Arc::from(k.allowed_origins);
                keys.insert(
                    k.sha256,
                    k.revoked
                        .is_none()
                        .then(|| Identity::new(c.id.clone(), store.plans[&c.plan].clone()).with_origins(origins)),
                );
            }
        }
        Self {
            keys,
            env_plan: store.plans["internal"].clone(),
            last_good,
            plans: store.plans,
        }
    }
}
#[derive(Clone, PartialEq, Eq)]
struct Stamp(u64, u64, i64, i64);
fn stamp(path: &Path) -> std::io::Result<Stamp> {
    let m = fs::metadata(path)?;
    Ok(Stamp(m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}
struct ReloadState {
    loaded: Option<Stamp>,
    failed: Option<Result<Stamp, std::io::ErrorKind>>,
}
pub struct Registry {
    path: PathBuf,
    stamp: Mutex<ReloadState>,
    current: RwLock<Arc<Loaded>>,
}
impl Registry {
    pub fn open(path: PathBuf) -> Result<Self> {
        let backup = path.with_file_name("clients.last-good.json");
        let before = stamp(&path).map_err(|e| e.kind());
        let current = Self::read_current(&path, &before);
        let (store, last_good) = match current {
            Ok(store) => (store, false),
            Err(error) => match Store::read(&backup) {
                Ok(store) => {
                    eprintln!("WARNING: USING LAST-GOOD CLIENT STORE; revocations made since then are not in force.");
                    (store, true)
                }
                Err(_) => return Err(error),
            },
        };
        Ok(Self {
            path,
            stamp: Mutex::new(ReloadState {
                loaded: if last_good { None } else { before.clone().ok() },
                failed: last_good.then_some(before),
            }),
            current: RwLock::new(Arc::new(Loaded::from_store(store, last_good))),
        })
    }
    fn read_current(path: &Path, before: &Result<Stamp, std::io::ErrorKind>) -> Result<Store> {
        ensure!(before.is_ok(), "Cannot read client store metadata");
        let store = Store::read(path)?;
        ensure!(*before == stamp(path).map_err(|e| e.kind()), "Client store changed while loading");
        Ok(store)
    }
    // Err means a new failure state, so the caller logs once. Retry unchanged
    // failures too: access can recover without changing inode/size/mtime.
    pub fn reload(&self) -> Result<bool> {
        let mut previous = self.stamp.lock().unwrap_or_else(PoisonError::into_inner);
        let before = stamp(&self.path).map_err(|e| e.kind());
        if previous.failed.is_none() && before.as_ref().ok() == previous.loaded.as_ref() {
            return Ok(false);
        }
        let store = match Self::read_current(&self.path, &before) {
            Ok(store) => store,
            Err(error) => {
                let changed = previous.failed.as_ref() != Some(&before);
                previous.failed = Some(before);
                return if changed { Err(error) } else { Ok(false) };
            }
        };
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(Loaded::from_store(store, false));
        previous.loaded = before.ok();
        previous.failed = None;
        Ok(true)
    }
    pub fn last_good(&self) -> bool {
        self.current.read().unwrap_or_else(PoisonError::into_inner).last_good
    }
    pub fn identify_who(&self, digest: &str, from_env: bool) -> Who {
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        match current.keys.get(digest) {
            // A revoked store key is refused here: never looked up elsewhere.
            Some(Some(client)) => Who::Key(client.clone()),
            Some(None) => Who::Refused,
            None if from_env => Who::Key(Identity::new("env", current.env_plan.clone())),
            None => Who::Unknown,
        }
    }
    pub fn identify(&self, digest: &str, from_env: bool) -> Option<Identity> {
        match self.identify_who(digest, from_env) {
            Who::Key(client) => Some(client),
            Who::Refused | Who::Unknown => None,
        }
    }
    pub fn contains(&self, digest: &str) -> bool {
        self.current.read().unwrap_or_else(PoisonError::into_inner).keys.contains_key(digest)
    }
    /// A non-internal, non-driving plan from the store, suitable for external public keys.
    pub fn public_plan(&self, name: &str) -> Option<Plan> {
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        current.plans.get(name).filter(|p| name != "internal" && !p.internal && !p.driving).cloned()
    }
    /// Resolves an external managed-key identity against a public plan in this store,
    /// returning `None` if `digest` already belongs to the store or the plan isn't public.
    pub fn managed_identity(&self, digest: &str, id: &str, name: &str) -> Option<Identity> {
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        if current.keys.contains_key(digest) {
            return None;
        }
        let plan = current.plans.get(name).filter(|p| name != "internal" && !p.internal && !p.driving)?.clone();
        Some(Identity::new(id, plan).with_managed(true))
    }
    #[cfg(test)]
    // Some(None) means revoked: it must shadow a matching legacy env key.
    pub fn lookup(&self, digest: &str) -> Option<Option<Identity>> {
        self.current.read().unwrap_or_else(PoisonError::into_inner).keys.get(digest).cloned()
    }
}

/// The engine's keys: environment keys (`SIDEWINDER_API_KEYS`, compared in
/// constant time when there's no store) and the client store, with per-key
/// rate, burst, daily and concurrency limits. It refuses no capability and
/// offers none.
#[derive(Default)]
pub struct ClientKeys {
    /// Keys a request may carry, padded, while there's no store.
    keys: Vec<PaddedKey>,
    env_hashes: HashSet<String>,
    clients: Option<Arc<Registry>>,
}
impl ClientKeys {
    /// These keys from the environment: hashed, and, without a store, kept
    /// padded to be compared in constant time.
    pub(crate) fn with_env(&self, keys: &[String]) -> ClientKeys {
        assert!(
            keys.iter().all(|k| !k.trim().is_empty() && k.len() <= KEY_BYTES),
            "Configured API keys must be nonempty and at most 1024 bytes"
        );
        ClientKeys {
            env_hashes: keys.iter().map(|k| hash(k)).collect(),
            keys: if self.clients.is_none() {
                keys.iter().map(|k| PaddedKey::new(k.as_bytes())).collect()
            } else {
                vec![]
            },
            clients: self.clients.clone(),
        }
    }
    /// The client store at `path`: only hashes are kept from then on.
    pub(crate) fn with_store(&self, path: PathBuf) -> Result<ClientKeys> {
        Ok(ClientKeys {
            keys: vec![],
            env_hashes: self.env_hashes.clone(),
            clients: Some(Arc::new(Registry::open(path)?)),
        })
    }
    pub fn clients(&self) -> Option<&Registry> {
        self.clients.as_deref()
    }
    pub fn env_hashes(&self) -> &HashSet<String> {
        &self.env_hashes
    }
    /// How many keys are kept to compare (none once there's a store).
    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize {
        self.keys.len()
    }
    /// Every configured key is compared, whatever matched before.
    fn valid(&self, key: &str) -> bool {
        let given = PaddedKey::new(key.as_bytes());
        let mut matched = subtle::Choice::from(0);
        for k in &self.keys {
            matched |= k.same(&given);
        }
        bool::from(matched)
    }
}
impl Keys for ClientKeys {
    fn identify(&self, key: &Presented) -> Who {
        let from_env = self.env_hashes.contains(key.digest);
        if let Some(store) = &self.clients {
            return store.identify_who(key.digest, from_env);
        } else if self.valid(key.key) {
            return Who::Key(Identity::new("env", Plan::internal()));
        }
        Who::Unknown
    }
    fn open(&self) -> bool {
        self.keys.is_empty() && self.clients.is_none()
    }
    fn reload(&self, _meter: &crate::usage::Meter) {
        if let Some(store) = &self.clients
            && store.reload().is_err()
        {
            eprintln!("Client store reload failed; keeping the last good store.");
        }
    }
    /// `clientStore`, after the maps, only where there's a store.
    fn health(&self, internal: bool, blocks: &mut Blocks) {
        if let (true, Some(store)) = (internal, &self.clients) {
            let state: &[u8] = if store.last_good() { b"\"last-good\"" } else { b"\"current\"" };
            blocks.push(Place::AfterMaps, "clientStore", state.to_vec());
        }
    }
}

/// Serialize local administrators so atomic replacement cannot lose an edit.
/// The lock inode is stable; never lock the store inode that rename replaces.
pub struct StoreLock(File);
impl StoreLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let lock = path.with_extension("lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(lock)?;
        loop {
            // SAFETY: `file` is a valid open descriptor owned by this function.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err).context("Cannot lock client store");
            }
        }
        Ok(Self(file))
    }
}
impl Drop for StoreLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: `self.0` is an open file descriptor owned by `StoreLock`.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::Temp;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn store_mode_keeps_zero_plaintext_env_keys() {
        let t = Temp::new();
        Store::defaults().write(&t.store()).unwrap();
        let keys = ClientKeys::default().with_env(&["env-only".into()]).with_store(t.store()).unwrap();
        assert_eq!(keys.kept(), 0, "store mode must retain only hashes");
    }

    #[test]
    fn poisoned_registry_locks_recover() {
        let t = Temp::new();
        Store::defaults().write(&t.store()).unwrap();
        let registry = Registry::open(t.store()).unwrap();
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = registry.current.write().unwrap_or_else(PoisonError::into_inner);
                panic!("poison current store");
            }))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = registry.stamp.lock().unwrap_or_else(PoisonError::into_inner);
                panic!("poison reload state");
            }))
            .is_err()
        );
        assert!(registry.identify(&hash("env-test"), true).is_some());
        assert!(!registry.last_good());
        Store::defaults().write(&t.store()).unwrap();
        assert!(registry.reload().unwrap());
        assert!(!registry.reload().unwrap());
    }

    #[test]
    fn non_root_store_writes_succeed_directly_in_temp_dir() {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let store = dir.join(format!("sidewinder-clients-nonroot-{pid}.json"));
        let last_good = dir.join("clients.last-good.json");
        let plans = dir.join("plans.json");
        let s = Store::defaults();
        s.write(&store).unwrap();
        assert!(store.exists());
        let _ = fs::remove_file(&store);
        // Use a dedicated subdirectory too in case concurrent tests write plans/last-good.
        let t = Temp::new();
        let nested_store = t.store();
        s.write(&nested_store).unwrap();
        s.write_last_good(&nested_store).unwrap();
        s.write_plans(&nested_store).unwrap();
        assert!(nested_store.exists());
        assert!(t.0.join(last_good.file_name().unwrap()).exists());
        assert!(t.0.join(plans.file_name().unwrap()).exists());
    }

    #[test]
    fn identify_who_classifies_atomically_across_concurrent_removals() {
        let t = Temp::new();
        let mut s = Store::defaults();
        s.add("active".into(), "Active".into(), "standard".into()).unwrap();
        s.add_hash("active", hash("active-secret")).unwrap();
        s.add("revoked".into(), "Revoked".into(), "standard".into()).unwrap();
        s.add_hash("revoked", hash("revoked-secret")).unwrap();
        s.revoke("revoked", "k1").unwrap();
        s.write(&t.store()).unwrap();

        let keys = ClientKeys::default()
            .with_env(&["env-secret".into(), "revoked-secret".into()])
            .with_store(t.store())
            .unwrap();
        let check = |secret: &str| {
            let digest = hash(secret);
            keys.identify(&Presented { key: secret, digest: &digest })
        };
        assert!(matches!(check("active-secret"), Who::Key(id) if id.id == "active"));
        assert!(matches!(check("revoked-secret"), Who::Refused), "revoked store key must shadow env key");
        assert!(matches!(check("env-secret"), Who::Key(id) if id.id == "env"));
        assert!(matches!(check("unknown-secret"), Who::Unknown));

        // Concurrently toggle a non-revoked key in and out of the store: single-lock
        // identify_who must observe either Who::Key or Who::Unknown, never Who::Refused.
        let store_path = t.store();
        let with_key = s.clone();
        let mut without_key = s;
        without_key.clients.retain(|c| c.id != "active");
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let keys_ref = &keys;
            let done_ref = &done;
            let reader = scope.spawn(move || {
                let digest = hash("active-secret");
                let presented = Presented {
                    key: "active-secret",
                    digest: &digest,
                };
                while !done_ref.load(std::sync::atomic::Ordering::Relaxed) {
                    assert!(
                        !matches!(keys_ref.identify(&presented), Who::Refused),
                        "concurrently removed active key must never misclassify as Refused"
                    );
                }
            });
            let registry = keys.clients().unwrap();
            for i in 0..40 {
                if i % 2 == 0 {
                    without_key.write(&store_path).unwrap();
                } else {
                    with_key.write(&store_path).unwrap();
                }
                let _ = registry.reload();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            reader.join().unwrap();
        });
    }
}
