//! A map's hierarchy and the profiles customized on it, loaded by the server
//! and CLI tools.
//!
//! The `.hier` beside a graph and every weights file beside it
//! (`<graph>.hier.<16 hex digits>`), each checked against the map: a file
//! of another map, hierarchy, format or weights version is refused with its
//! reason, and the map serves without it. A request's estimate is the
//! profile whose key is the request's own (λ = 1), or else the one that
//! bounds it with the least λ (`cost::lowering`); never one for a model
//! with a negative turn price.

use super::customize::{Estimate, Potentials};
use super::distance::{self, DistancePotentials};
use super::turn_table::{self, TurnTable};
use super::weights::{self, ArcWeights, Profile};
use super::{Down, Hierarchy, Loaded};
use crate::cost::{self, Params};
use crate::graph::Graph;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

/// One profile's weights, as loaded.
pub struct Pooled {
    /// The built-in's name, as the file gives it.
    pub name: String,
    /// What it was customized for: its lower-bound parameters, whether each
    /// direction carries folded turns, whether split-turn (`a + b`) folding was
    /// used, and any car delay knobs baked into car turns.
    pub params: Params,
    pub least_turn: bool,
    pub turn_split: bool,
    pub car_knobs: Option<crate::car::Knobs>,
    /// The key's hash under this binary (`Profile::key_hash`).
    pub key_hash: String,
    /// Complete normalized key stored in the weights metadata.
    pub key: serde_json::Value,
    /// Whether this weights file dropped dominated arcs (`counts.pruned > 0`, or
    /// missing `counts.pruned` metadata, failing closed). Per-arc `Mix2` mixing
    /// requires both endpoints to be unpruned (`!pruned`).
    pub pruned: bool,
    /// Number of `NO_WAY` (`INF`) directed arc entries (`counts.none`), when
    /// recorded in metadata. Matching `none_arcs` across unpruned `distance_influence`
    /// brackets guarantees identical finite arc support (no `f32::MAX` overflow
    /// in the upper endpoint).
    pub none_arcs: Option<u64>,
    pub path: PathBuf,
    pub potentials: Arc<Potentials>,
}

/// One profile's turn-table CCH, as loaded.
pub struct PooledTurnTable {
    pub name: String,
    pub params: Params,
    pub car_knobs: Option<crate::car::Knobs>,
    pub key_hash: String,
    pub key: serde_json::Value,
    pub path: PathBuf,
    pub table: Arc<TurnTable>,
}

/// A map's hierarchy and its profiles.
pub struct Pool {
    /// The hierarchy's id, as its file records it.
    pub id: String,
    pub path: PathBuf,
    /// The hierarchy topology shared by every profile, kept directly so
    /// [`topology`](Self::topology) never panics on an empty pool.
    pub topology: Arc<Hierarchy>,
    pub profiles: Vec<Pooled>,
    /// Static startup turn-table CCH profiles loaded from `<hier>.<hash>.tt` sidecars.
    pub turn_tables: Vec<PooledTurnTable>,
    /// Hot-loaded on-demand custom turn-table CCH profiles (server customizer).
    dynamic_turn_tables: RwLock<Vec<Arc<PooledTurnTable>>>,
    /// Lock-free count of `dynamic_turn_tables` so static-only servers never
    /// acquire the `RwLock` on `turn_table_for`.
    dynamic_tt_count: AtomicUsize,
    /// Optional symmetric physical-distance CCH sidecar (`SWDIST01`, `<hier>.dist`).
    pub distance: Option<Arc<DistancePotentials>>,
    /// Shared inverse rank table (`order[rank] -> junction`), populated eagerly
    /// on load when legacy `SWTTCH01` turn-table sidecars are present.
    #[doc(hidden)]
    pub order: Arc<OnceLock<Vec<u32>>>,
    /// The downward lists, as mapped: read only by legacy `SWTTCH01` turn-table
    /// CCH queries; scalar potential queries, `SWTTCH02`/`SWTTCH03` turn-table
    /// queries, and on-demand customization never touch them. `None` when
    /// `.hier` was built with `--no-down`.
    pub down: Option<Arc<Down>>,
    /// Weights files left out, each with its reason, for the log.
    pub refused: Vec<String>,
}

/// A weights file beside `hier`: its name is the hierarchy's and a dot and
/// 16 hex digits.
fn is_weights(hier: &Path, file: &Path) -> bool {
    let (Some(stem), Some(name)) = (hier.file_name().and_then(|n| n.to_str()), file.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A turn-table CCH file beside `hier`: `<hier>.<16 hex digits>.tt`.
fn is_turn_table(hier: &Path, file: &Path) -> bool {
    let (Some(stem), Some(name)) = (hier.file_name().and_then(|n| n.to_str()), file.file_name().and_then(|n| n.to_str())) else {
        return false;
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".tt"))
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl Pool {
    /// The hierarchy at `hier` (`hierarchy::path_for(graph)`) and every
    /// weights file beside it, made for `g`. Err: the hierarchy itself is
    /// refused (unreadable, another format, another map). A weights file
    /// refused is left out and named in `refused`.
    pub fn load(hier: &Path, g: &Graph) -> Result<Pool> {
        let Loaded { hierarchy, down, meta } = super::load(hier, g)?;
        let id = meta["id"].as_str().context("the hierarchy has no id")?.to_string();
        let arcs = hierarchy.n_arcs();
        let topology = Arc::new(hierarchy);
        let dir = match hier.parent() {
            Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .with_context(|| format!("listing {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        let mut files: Vec<PathBuf> = entries.iter().filter(|p| is_weights(hier, p)).cloned().collect();
        files.sort();
        let mut tt_files: Vec<PathBuf> = entries.into_iter().filter(|p| is_turn_table(hier, p)).collect();
        tt_files.sort();
        let down = down.map(Arc::new);
        let order = Arc::new(OnceLock::new());
        let mut pool = Pool {
            id,
            path: hier.to_path_buf(),
            topology: topology.clone(),
            profiles: Vec::new(),
            turn_tables: Vec::new(),
            dynamic_turn_tables: RwLock::new(Vec::new()),
            dynamic_tt_count: AtomicUsize::new(0),
            distance: None,
            order: order.clone(),
            down: down.clone(),
            refused: Vec::new(),
        };
        for path in files {
            match Self::profile(&path, g, &pool.id, arcs, &topology) {
                Ok(p) if pool.profiles.iter().any(|q| q.key == p.key) => {
                    pool.refused.push(format!("{}: the same profile as another file", path.display()));
                }
                Ok(p) => pool.profiles.push(p),
                Err(e) => pool.refused.push(format!("{}: {e:#}", path.display())),
            }
        }
        for path in tt_files {
            match Self::turn_table_profile(&path, g, &pool.id, &topology, down.clone(), &order) {
                Ok(p) if pool.turn_tables.iter().any(|q| q.key == p.key) => {
                    pool.refused.push(format!("{}: the same turn-table profile as another file", path.display()));
                }
                Ok(p) => pool.turn_tables.push(p),
                Err(e) => pool.refused.push(format!("{}: {e:#}", path.display())),
            }
        }
        let dist_path = distance::path_for(hier);
        if dist_path.exists() {
            match distance::load(&dist_path, g, &pool.id, topology.clone()) {
                Ok(loaded) => pool.distance = Some(loaded.distance),
                Err(e) => pool.refused.push(format!("{}: {e:#}", dist_path.display())),
            }
        }
        let has_v1_tt = pool.turn_tables.iter().any(|t| t.table.format_version() == 1);
        if !has_v1_tt {
            // Pure-V2/V3 or empty turn-table pool: release any temporary inverse rank
            // table built while validating a refused V1 file and never force `order`
            // (V2/V3 tables carry their own isolated empty `OnceLock` and never pin it).
            pool.order = Arc::new(OnceLock::new());
        } else if let Err(e) = turn_table::io::ensure_order(&topology, &order) {
            // Corrupt rank permutation in `.hier`: refuse loaded `.tt` sidecars rather than panicking on query.
            for t in pool.turn_tables.drain(..) {
                pool.refused.push(format!("{}: invalid hierarchy rank permutation: {e:#}", t.path.display()));
            }
            pool.order = Arc::new(OnceLock::new());
        }
        Ok(pool)
    }

    fn turn_table_profile(
        path: &Path,
        g: &Graph,
        id: &str,
        topology: &Arc<Hierarchy>,
        down: Option<Arc<Down>>,
        order: &Arc<OnceLock<Vec<u32>>>,
    ) -> Result<PooledTurnTable> {
        let loaded = turn_table::load(path, g, id, topology.clone(), down, order.clone())?;
        let key = &loaded.meta["key"];
        let params: Params = serde_json::from_value(key["params"].clone()).context("turn-table key has no parameters")?;
        let opened = key["opened"].as_bool().context("turn-table key has no opened flag")?;
        anyhow::ensure!(!opened, "turn-table sidecar must be customized with private streets closed");
        anyhow::ensure!(!params.sides, "turn-table sidecar cannot be built for sided walks");
        anyhow::ensure!(!params.alleycat, "turn-table sidecar cannot be built for scofflaw/alleycat profiles");
        anyhow::ensure!(params.nonnegative_turns(), "turn-table sidecar has negative turn prices");
        anyhow::ensure!(
            !(params.is_car() && (!params.car_turn_per_km.is_finite() || params.car_turn_per_km > 0.0)),
            "turn-table sidecar cannot be built for leg-length-dependent car turn penalties"
        );
        let car_knobs: Option<crate::car::Knobs> = if params.is_car() {
            let k: crate::car::Knobs = serde_json::from_value(key["car_knobs"].clone()).context("car turn-table key missing car_knobs")?;
            anyhow::ensure!(k.nonnegative(), "car turn-table sidecar has negative or non-finite car_knobs");
            Some(k)
        } else {
            None
        };
        let name = loaded.meta["profile"].as_str().unwrap_or_default().to_string();
        let parametric = loaded.table.parametric_spec().cloned();
        let decoded = turn_table::Profile {
            name: name.clone(),
            params: params.clone(),
            car_knobs,
            parametric,
        };
        let key_hash = decoded.key_hash();
        let key = decoded.key();
        Ok(PooledTurnTable {
            name,
            params,
            car_knobs,
            key_hash,
            key,
            path: path.to_path_buf(),
            table: loaded.table,
        })
    }

    /// One weights file, checked: the map's, the hierarchy's, and on a map
    /// with private streets' facts customized with them open under today's
    /// rule, so a leg that opens its own ends keeps an admissible
    /// estimate.
    fn profile(path: &Path, g: &Graph, id: &str, arcs: usize, topology: &Arc<Hierarchy>) -> Result<Pooled> {
        let w = weights::load(path, g, id, arcs)?;
        let key = &w.meta["key"];
        let params: Params = serde_json::from_value(key["params"].clone()).context("its key has no parameters")?;
        let least_turn = key["least_turn"].as_bool().context("its key has no least_turn")?;
        let opened = key["opened"].as_bool().context("its key has no opened")?;
        let turn_split = match key.get("turn_split") {
            None | Some(serde_json::Value::Null) => false,
            Some(v) => v.as_bool().context("its key has non-boolean turn_split")?,
        };
        anyhow::ensure!(!turn_split || least_turn, "turn_split set without least_turn");
        if !params.is_car() {
            anyhow::ensure!(opened, "customized with private streets closed; run `sidewinder hierarchy --customize` again");
            anyhow::ensure!(
                w.meta["rider_ends"]["rules"].as_u64() == Some(crate::rider_ends::RULES),
                "customized under another private-street rule; run `sidewinder hierarchy --customize` again"
            );
        }
        anyhow::ensure!(!least_turn || params.nonnegative_turns(), "least turns folded in under a negative turn price");
        anyhow::ensure!(!(params.foot && least_turn), "least turns folded in for a walking profile");
        let car_knobs: Option<crate::car::Knobs> = if params.is_car() && least_turn {
            let k = crate::car::Knobs::from_strict_json(&key["car_knobs"]).context("car least_turn weights key has invalid car_knobs")?;
            anyhow::ensure!(k.nonnegative(), "car least_turn weights file has negative or non-finite car_knobs");
            anyhow::ensure!(
                k == *crate::car::knobs(),
                "car least_turn weights file was customized under different car_knobs; run `sidewinder hierarchy --customize` again"
            );
            Some(k)
        } else {
            anyhow::ensure!(
                key.get("car_knobs").is_none_or(|v| v.is_null()),
                "unexpected car_knobs on non-car or non-least_turn weights file"
            );
            None
        };
        let name = w.meta["profile"].as_str().unwrap_or_default().to_string();
        // The key as this binary writes it, from the decoded parameters, not
        // the file's text: JSON can change a float's last digit on the way
        // back, and a field added since the file was made has its default.
        let decoded = Profile {
            name: name.clone(),
            params: params.clone(),
            least_turn,
            turn_split,
            opened,
            car_knobs,
        };
        let key_hash = decoded.key_hash();
        let key = decoded.key();
        let (ArcWeights::U16(_), ArcWeights::U16(_)) = (&w.up, &w.down) else {
            anyhow::bail!("not u16 weights");
        };
        let pruned_count = w.meta["counts"]["pruned"].as_u64();
        let pruned = pruned_count.is_none_or(|n| n > 0);
        // True unreachable directed-arc count (excluding dominated arcs pruned to NO_WAY).
        // When `counts.pruned` is absent (legacy metadata), fall back to `counts.none`
        // for vertex-level blending while `pruned = true` still blocks per-arc `Mix2`.
        let none_arcs = match (w.meta["counts"]["none"].as_u64(), pruned_count) {
            (Some(none), Some(p)) => none.checked_sub(p),
            (Some(none), None) => Some(none),
            (None, _) => None,
        };
        Ok(Pooled {
            name,
            params,
            least_turn,
            turn_split,
            car_knobs,
            key_hash,
            key,
            pruned,
            none_arcs,
            path: path.to_path_buf(),
            potentials: Arc::new(Potentials {
                topology: topology.clone(),
                up: w.up,
                down: w.down,
            }),
        })
    }

    /// The hierarchy shared by every profile (safe even on an empty pool).
    pub fn topology(&self) -> &Arc<Hierarchy> {
        &self.topology
    }

    /// Whether this pool's `.hier` carries downward topology (`down_first`,
    /// `down_head`, `down_arc`).
    pub fn has_down(&self) -> bool {
        self.down.is_some()
    }

    /// A weights file anywhere (the server's cache of customized profiles),
    /// read and checked as one beside the hierarchy is.
    pub fn weights(&self, path: &Path, g: &Graph) -> Result<Pooled> {
        let topology = self.topology().clone();
        Self::profile(path, g, &self.id, topology.n_arcs(), &topology)
    }

    /// Populates and validates the shared inverse rank table (`order[rank] -> junction`)
    /// on the calling thread, returning a slice view into it.
    pub fn ensure_order(&self) -> Result<&[u32]> {
        turn_table::io::ensure_order(&self.topology, &self.order).context("invalid hierarchy rank permutation")
    }

    /// Returns the shared inverse rank table (`order[rank] -> junction`) if it
    /// has already been populated (e.g. by a loaded `SWTTCH01` sidecar), without
    /// allocating a persistent `4 * n` table for `SWTTCH02`/`SWTTCH03`-only pools.
    pub fn order_if_loaded(&self) -> Option<&[u32]> {
        self.order.get().map(Vec::as_slice)
    }

    /// A turn-table CCH sidecar anywhere (the server's on-demand cache),
    /// read and checked as one beside the hierarchy is.
    ///
    /// For `SWTTCH01`, enforces `has_down()` and populates `self.order` on the
    /// calling thread. For `SWTTCH02`/`SWTTCH03`, loads cleanly even when `down`
    /// is absent without populating or retaining `self.order`.
    pub fn load_turn_table(&self, path: &Path, g: &Graph) -> Result<PooledTurnTable> {
        let loaded = Self::turn_table_profile(path, g, &self.id, &self.topology, self.down.clone(), &self.order)?;
        if loaded.table.format_version() == 1 {
            self.ensure_order()?;
        }
        Ok(loaded)
    }

    /// Hot-attaches a dynamically customized turn-table CCH profile.
    pub fn insert_turn_table(&self, tt: Arc<PooledTurnTable>) {
        let replaced = {
            let mut dyn_tts = self.dynamic_turn_tables.write().unwrap_or_else(PoisonError::into_inner);
            let old = if let Some(slot) = dyn_tts.iter_mut().find(|x| x.key_hash == tt.key_hash) {
                Some(std::mem::replace(slot, tt))
            } else {
                dyn_tts.push(tt);
                None
            };
            self.dynamic_tt_count.store(dyn_tts.len(), Ordering::Release);
            old
        };
        drop(replaced);
    }

    /// Detaches a dynamically customized turn-table CCH profile by `key_hash`.
    /// Returns the removed `Arc` so the caller can drop it outside locks.
    pub fn remove_turn_table(&self, key_hash: &str) -> Option<Arc<PooledTurnTable>> {
        let mut dyn_tts = self.dynamic_turn_tables.write().unwrap_or_else(PoisonError::into_inner);
        let pos = dyn_tts.iter().position(|x| x.key_hash == key_hash)?;
        let removed = dyn_tts.remove(pos);
        self.dynamic_tt_count.store(dyn_tts.len(), Ordering::Release);
        Some(removed)
    }

    /// Whether `p` has a prebuilt static turn-table CCH sidecar beside `.hier`
    /// (either an exact scalar `SWTTCH01`/`SWTTCH02` match or a covering
    /// parametric `SWTTCH03` sidecar).
    pub fn has_static_turn_table(&self, g: &Graph, p: &Params) -> bool {
        if p.sides || p.alleycat || self.turn_tables.is_empty() {
            return false;
        }
        let Some(profile) = turn_table::Profile::of(g, "", p) else {
            return false;
        };
        let hash = profile.key_hash();
        let key = profile.key();
        self.turn_tables.iter().any(|x| x.key_hash == hash && x.key == key) || Self::find_parametric_turn_table(self.turn_tables.iter(), &profile).is_some()
    }

    fn find_parametric_turn_table<'a>(tables: impl Iterator<Item = &'a PooledTurnTable>, profile: &turn_table::Profile) -> Option<&'a Arc<TurnTable>> {
        if profile.params.is_car() {
            return None;
        }
        let d = profile.params.distance_influence;
        if !d.is_finite() {
            return None;
        }
        let mut best: Option<(bool, f32, &'a Arc<TurnTable>)> = None;
        for x in tables {
            let Some(spec) = x.table.parametric_spec() else {
                continue;
            };
            if !spec.contains(d) || x.car_knobs != profile.car_knobs || !x.params.same_except_distance_influence(&profile.params) {
                continue;
            }
            let exact = spec.is_pinned_exact(d);
            let span = spec.d_max - spec.d_min;
            let better = best.is_none_or(|(b_exact, b_span, _)| (!exact).cmp(&!b_exact).then_with(|| span.total_cmp(&b_span)).is_lt());
            if better {
                best = Some((exact, span, &x.table));
            }
        }
        best.map(|(_, _, t)| t)
    }

    /// The estimate for a request's model `p` on `g`: the weights
    /// customized for `p`'s own lower-bound key, as they are; or else the
    /// profile that bounds `p` best, divided by what `p` can lower a cost
    /// to and with what it adds a metre (`cost::bound`, turn prices counted
    /// where least turns are folded in): the least divisor, then the least
    /// a metre, so more of the model's weight is the potential's (for example, a
    /// retry over Safer's highest rung takes the rung's). Between two
    /// profiles that differ from a built-in model only in their distance
    /// influence (Safer and a rung of its detour cap), a blend of
    /// both (`blend`). None for a model with a negative turn price (the
    /// estimate would overestimate), a sided walk whose absent side costs
    /// less than its street, or a model no profile here bounds.
    pub fn potential_for(&self, g: &Graph, p: &Params) -> Option<Estimate> {
        Self::potential_among(g, p, &self.profiles.iter().collect::<Vec<_>>())
    }

    /// `potential_for`, together with an optional second certified lower bound
    /// for loose custom profiles (`potentials_among`).
    pub fn potentials_for(&self, g: &Graph, p: &Params) -> Option<(Estimate, Option<Estimate>)> {
        Self::potentials_among(g, p, &self.profiles.iter().collect::<Vec<_>>())
    }

    /// `potential_for` over these profiles: the pool's, and the server's
    /// cached ones beside them.
    pub fn potential_among(g: &Graph, p: &Params, profiles: &[&Pooled]) -> Option<Estimate> {
        Self::potentials_among(g, p, profiles).map(|(primary, _)| primary)
    }

    /// `potential_among`, also returning a complementary second certified lower
    /// bound for loose custom profiles so A* can evaluate `max(b1, b2)`.
    /// Non-custom models (and exact matches / blends) return `None` as the
    /// second bound, preserving their estimates verbatim.
    pub fn potentials_among(g: &Graph, p: &Params, profiles: &[&Pooled]) -> Option<(Estimate, Option<Estimate>)> {
        if !p.nonnegative_turns()
            || (p.is_car() && !crate::car::knobs().nonnegative())
            || (p.sides && (p.absent_side_factor.is_nan() || p.absent_side_factor < 1.0))
        {
            return None;
        }
        let profile = Profile::of(g, "", p);
        let hash = profile.key_hash();
        let key = profile.key();
        if let Some(own) = profiles.iter().find(|x| x.key_hash == hash && x.key == key) {
            return Some((Estimate::exact(own.potentials.clone()), None));
        }
        if let Some(e) = Self::blend(&profile, profiles) {
            return Some((e, None));
        }
        let mut best: Option<(&Pooled, f32, f32)> = None;
        let mut candidates: Vec<(&Pooled, f32, f32)> = Vec::new();
        for &x in profiles {
            let Some((divide, per_m)) = cost::bound(&x.params, p, x.least_turn) else {
                continue;
            };
            if p.custom {
                candidates.push((x, divide, per_m));
            }
            if best.is_none_or(|(bx, bd, bp)| {
                divide
                    .total_cmp(&bd)
                    .then(per_m.total_cmp(&bp))
                    .then_with(|| bx.turn_split.cmp(&x.turn_split))
                    .then_with(|| bx.least_turn.cmp(&x.least_turn))
                    .then_with(|| {
                        if p.is_car() {
                            (bx.params.car_motorway_extra + bx.params.car_trunk_extra).total_cmp(&(x.params.car_motorway_extra + x.params.car_trunk_extra))
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    })
                    .is_lt()
            }) {
                best = Some((x, divide, per_m));
            }
        }
        let (primary_pooled, divide, per_m) = best?;
        let primary = Estimate {
            potentials: primary_pooled.potentials.clone(),
            divide,
            per_m,
            blend: None,
        };
        let secondary = if p.custom {
            Self::pick_secondary(primary_pooled, divide, per_m, &candidates)
        } else {
            None
        };
        Some((primary, secondary))
    }

    /// Pick the best complementary second certified bound for a custom profile.
    /// Skips candidates that are absurdly looser than `primary`, and prefers a
    /// complementary profile family (different `rules` or `distance_influence`)
    /// when divisors are close.
    fn pick_secondary(primary: &Pooled, p_divide: f32, p_per_m: f32, candidates: &[(&Pooled, f32, f32)]) -> Option<Estimate> {
        const MAX_SECONDARY_RATIO: f32 = 3.0;
        let loose = p_divide > 1.05 || p_per_m > 0.0;
        let max_divide = if loose { p_divide * MAX_SECONDARY_RATIO } else { 1.5 };
        let rank = |x: &Pooled, divide: f32| {
            let same_family = x.params.rules == primary.params.rules && (x.params.distance_influence - primary.params.distance_influence).abs() < 1e-3;
            if same_family { divide * 1.15 } else { divide }
        };
        candidates
            .iter()
            .copied()
            .filter(|&(x, divide, _)| {
                !Arc::ptr_eq(&x.potentials, &primary.potentials)
                    && divide <= max_divide
                    && !(x.params.same_serialized(&primary.params) && x.least_turn <= primary.least_turn && x.turn_split <= primary.turn_split)
            })
            .min_by(|&(ax, ad, ap), &(bx, bd, bp)| {
                rank(ax, ad)
                    .total_cmp(&rank(bx, bd))
                    .then(ad.total_cmp(&bd))
                    .then(ap.total_cmp(&bp))
                    .then(bx.turn_split.cmp(&ax.turn_split))
                    .then(bx.least_turn.cmp(&ax.least_turn))
            })
            .map(|(x, divide, per_m)| Estimate {
                potentials: x.potentials.clone(),
                divide,
                per_m,
                blend: None,
            })
    }

    /// The estimate for a model between two profiles that differ from it
    /// only in their distance influence, one lower and one higher (e.g., a
    /// detour cap's retry, between Safer and Safer at a rung of the
    /// ladder, `plan::DETOUR_STEPS`). A stretch's weight is its time over
    /// its priority, plus its length times the distance influence, plus
    /// (folded in) its turn contribution; all three models
    /// agree on everything but the influence, so the model's weight is
    /// exactly `1 - c` times the lower one's plus `c` times the higher
    /// one's, `c` its influence's share of the way from the lower's to the
    /// higher's, and the same sets of stretches are usable. Any way on then
    /// costs at least `1 - c` times the lower's potential plus `c` times
    /// the higher's (the least of a sum is at least the sum of the
    /// leasts). Each part is taken a little less, for the f32 sums, as
    /// `cost::bound` does. The nearest such pair; None without one.
    ///
    /// Never mixes a legacy `turn_split: false` rung with a new `turn_split: true`
    /// rung; prefers a matching `turn_split` pair and falls back to a pure legacy
    /// pair if only legacy rungs are present.
    fn blend(profile: &Profile, profiles: &[&Pooled]) -> Option<Estimate> {
        Self::blend_with_split(profile, profiles, profile.turn_split)
            .or_else(|| profile.turn_split.then(|| Self::blend_with_split(profile, profiles, false)).flatten())
    }

    fn blend_with_split(profile: &Profile, profiles: &[&Pooled], want_split: bool) -> Option<Estimate> {
        let d = profile.params.distance_influence;
        if !d.is_finite() {
            return None;
        }
        let mut lower: Option<&Pooled> = None;
        let mut upper: Option<&Pooled> = None;
        for &x in profiles {
            let xd = x.params.distance_influence;
            if x.least_turn != profile.least_turn
                || x.turn_split != want_split
                || x.car_knobs != profile.car_knobs
                || !xd.is_finite()
                || !x.params.same_except_distance_influence(&profile.params)
            {
                continue;
            }
            if xd < d && lower.is_none_or(|cur| xd > cur.params.distance_influence) {
                lower = Some(x);
            } else if xd > d && upper.is_none_or(|cur| xd < cur.params.distance_influence) {
                upper = Some(x);
            }
        }
        let (lower, upper) = (lower?, upper?);
        // If `upper` overflowed `f32::MAX` to extra `NO_WAY` arcs relative to `lower`,
        // blending `lower` with `upper` could turn a finite intermediate weight into
        // `INF`. For unpruned endpoints with `d_lo < d_hi`, `NO_WAY(lo) ⊆ NO_WAY(hi)`,
        // so identical `counts.none` certifies identical finite support in O(1).
        if lower.none_arcs.is_none() || lower.none_arcs != upper.none_arcs {
            return None;
        }
        let lo = f64::from(lower.params.distance_influence);
        let hi = f64::from(upper.params.distance_influence);
        let c = (f64::from(d) - lo) / (hi - lo);
        if !(c > 0.0 && c < 1.0) {
            return None;
        }
        let less = 1.0 - 1e-4;
        let c0 = super::customize::f32_down((1.0 - c) * less);
        let c1 = super::customize::f32_down(c * less);
        if !lower.pruned
            && !upper.pruned
            && c0 > 1e-30
            && c1 > 1e-30
            && Arc::ptr_eq(&lower.potentials.topology, &upper.potentials.topology)
            && let (ArcWeights::U16(lo_up), ArcWeights::U16(hi_up), ArcWeights::U16(lo_down), ArcWeights::U16(hi_down)) =
                (&lower.potentials.up, &upper.potentials.up, &lower.potentials.down, &upper.potentials.down)
            && lo_up.len() == hi_up.len()
            && lo_down.len() == hi_down.len()
        {
            let potentials = Arc::new(Potentials {
                topology: lower.potentials.topology.clone(),
                up: ArcWeights::Mix2([lo_up.clone(), hi_up.clone()], [c0, c1]),
                down: ArcWeights::Mix2([lo_down.clone(), hi_down.clone()], [c0, c1]),
            });
            return Some(Estimate::exact(potentials));
        }
        let c32 = c as f32;
        let less32 = 1.0 - 1e-4;
        let share0 = (1.0 - c32) * less32;
        let share1 = c32 * less32;
        (share0 > 0.0 && share1 > 0.0).then(|| Estimate {
            potentials: lower.potentials.clone(),
            divide: 1.0 / share0,
            per_m: 0.0,
            blend: Some((upper.potentials.clone(), share1)),
        })
    }

    /// Matching turn-table CCH for `p` on `g`, when loaded: exact scalar
    /// `SWTTCH01`/`SWTTCH02` (static, then dynamic for custom profiles), else a
    /// covering parametric `SWTTCH03` sidecar whose `distance_influence` range
    /// contains `p.distance_influence` and whose non-parametric parameters match
    /// identically (static, then dynamic for custom profiles).
    ///
    /// Never matches across different profiles, looser bounds, blends, sided
    /// walks, or scofflaw/alleycat profiles. Dynamic on-demand tables attach
    /// strictly to custom profiles (`p.custom == true`).
    pub fn turn_table_for(&self, g: &Graph, p: &Params) -> Option<Arc<TurnTable>> {
        if p.sides || p.alleycat {
            return None;
        }
        let check_dynamic = p.custom && self.dynamic_tt_count.load(Ordering::Acquire) > 0;
        if self.turn_tables.is_empty() && !check_dynamic {
            return None;
        }
        let profile = turn_table::Profile::of(g, "", p)?;
        let hash = profile.key_hash();
        let key = profile.key();
        if let Some(x) = self.turn_tables.iter().find(|x| x.key_hash == hash && x.key == key) {
            return Some(x.table.clone());
        }
        if check_dynamic {
            let dyn_tts = self.dynamic_turn_tables.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(x) = dyn_tts.iter().find(|x| x.key_hash == hash && x.key == key) {
                return Some(x.table.clone());
            }
        }
        if let Some(t) = Self::find_parametric_turn_table(self.turn_tables.iter(), &profile) {
            return Some(t.clone());
        }
        if check_dynamic {
            let dyn_tts = self.dynamic_turn_tables.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(t) = Self::find_parametric_turn_table(dyn_tts.iter().map(Arc::as_ref), &profile) {
                return Some(t.clone());
            }
        }
        None
    }

    /// Tightest loaded turn-table CCH that strictly dominates `p` with
    /// penalty-only cost differences (`cost::exact_dominance`), for exact
    /// zero-touch optimality certification when `turn_table_for(g, p)` is `None`.
    ///
    /// Parametric `SWTTCH03` sidecars are eligible ONLY when
    /// `spec.is_pinned_exact(p.distance_influence)` holds (`0.000%` thinning
    /// error), never at an `ε`-thinned intermediate `distance_influence`.
    /// Dynamic on-demand tables are considered only for custom profiles
    /// (`p.custom == true`), matching `turn_table_for`.
    pub fn certifying_turn_table_for(&self, g: &Graph, p: &Params) -> Option<(Arc<TurnTable>, Params)> {
        if turn_table::check_eligible(p).is_err() {
            return None;
        }
        let check_dynamic = p.custom && self.dynamic_tt_count.load(Ordering::Acquire) > 0;
        if self.turn_tables.is_empty() && !check_dynamic {
            return None;
        }
        if self.turn_table_for(g, p).is_some() {
            return None;
        }
        let active_car_knobs = p.is_car().then(|| *crate::car::knobs());
        let mut best: Option<(bool, usize, u8, Arc<TurnTable>, Params)> = None;
        let mut consider = |x: &PooledTurnTable| {
            if x.car_knobs != active_car_knobs {
                return;
            }
            let base = if let Some(spec) = x.table.parametric_spec() {
                if p.is_car() || !spec.is_pinned_exact(p.distance_influence) {
                    return;
                }
                let mut b = x.params.clone();
                b.distance_influence = p.distance_influence;
                b
            } else {
                x.params.clone()
            };
            let Some(dom) = cost::exact_dominance(&base, p) else {
                return;
            };
            let diffs = cost::dominance_diff_count(&base, p);
            let fmt_rank: u8 = match x.table.format_version() {
                2 => 0,
                3 => 1,
                _ => 2,
            };
            let better = best
                .as_ref()
                .is_none_or(|(b_turns, b_diffs, b_rank, _, _)| (!dom.turns_identical, diffs, fmt_rank) < (!*b_turns, *b_diffs, *b_rank));
            if better {
                best = Some((dom.turns_identical, diffs, fmt_rank, x.table.clone(), base));
            }
        };
        for x in &self.turn_tables {
            consider(x);
        }
        if check_dynamic {
            let dyn_tts = self.dynamic_turn_tables.read().unwrap_or_else(PoisonError::into_inner);
            for x in dyn_tts.iter() {
                consider(x);
            }
        }
        best.map(|(_, _, _, table, params)| (table, params))
    }

    /// Symmetric physical-distance CCH sidecar (`SWDIST01`, `<hier>.dist`) when
    /// loaded and strictly admissible for `p`.
    pub fn distance_for(&self, p: &Params) -> Option<Arc<DistancePotentials>> {
        let d = self.distance.as_ref()?;
        if !p.nonnegative_turns()
            || (p.is_car() && !crate::car::knobs().nonnegative())
            || (p.sides && (p.absent_side_factor.is_nan() || p.absent_side_factor < 1.0))
            || !d.admits_params(p)
        {
            return None;
        }
        Some(d.clone())
    }

    /// Which profile `potential_for` takes for `p`, with its divisor and
    /// weight a metre: for logs, health and benches.
    pub fn which(&self, g: &Graph, p: &Params) -> Option<(&str, f32, f32)> {
        let e = self.potential_for(g, p)?;
        let x = self.profiles.iter().find(|x| e.potentials.references_primary(&x.potentials))?;
        Some((x.name.as_str(), e.divide, e.per_m))
    }

    /// The private-street rule the pool's weights were customized under
    /// (`rider_ends::Marks`): today's, for every rider's profile on a
    /// map with the facts (`profile` refuses any other); None when it has no
    /// rider's profile, so riders' estimates come from elsewhere.
    pub fn rider_ends(&self) -> Option<u64> {
        self.profiles.iter().any(|x| !x.params.is_car()).then_some(crate::rider_ends::RULES)
    }

    /// The profiles' names, in file order, without a built-in's rungs
    /// (`safer-at-1600`), which serve only its detour cap's retries:
    /// what health lists.
    pub fn names(&self) -> Vec<&str> {
        self.profiles.iter().map(|x| x.name.as_str()).filter(|n| !n.contains("-at-")).collect()
    }

    /// Every profile's name, rungs too: what the server reports it loaded.
    pub fn all_names(&self) -> Vec<&str> {
        self.profiles.iter().map(|x| x.name.as_str()).collect()
    }

    /// Turn-table CCH profiles loaded beside the hierarchy, in file order.
    pub fn turn_table_names(&self) -> Vec<&str> {
        self.turn_tables.iter().map(|x| x.name.as_str()).collect()
    }

    /// Heap bytes held by the shared inverse rank table (`order[rank] -> junction`),
    /// populated eagerly when turn-table sidecars are loaded.
    pub fn order_bytes(&self) -> usize {
        self.order.get().map_or(0, |o| o.capacity() * std::mem::size_of::<u32>())
    }

    /// Total mapped and heap bytes held by this pool: topology, downward lists
    /// (if present), shared inverse rank table, profile weights, and turn-table
    /// sidecars.
    pub fn bytes(&self) -> usize {
        let h = &*self.topology;
        let topo = 4 * (h.rank.len() + h.up_first.len() + h.up_head.len() + h.parent.len());
        let down = self.down.as_deref().map_or(0, |d| 4 * (d.first.len() + d.head.len() + d.arc.len()));
        let weights: usize = self.profiles.iter().map(|p| p.potentials.up.bytes() + p.potentials.down.bytes()).sum();
        let tables: usize = self.turn_tables.iter().map(|t| t.table.bytes()).sum();
        let dyn_tables: usize = if self.dynamic_tt_count.load(Ordering::Acquire) > 0 {
            self.dynamic_turn_tables
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .map(|t| t.table.bytes())
                .sum()
        } else {
            0
        };
        let distance = self.distance.as_ref().map_or(0, |d| d.bytes());
        topo + down + self.order_bytes() + weights + tables + dyn_tables + distance
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Metric;
    use crate::hierarchy::{Junctions, OrderParams, junction_hierarchy, junction_order, stamp_of};
    use crate::kinds::{BUSY, RoadClass};
    use crate::preferences;
    use crate::search::{LOWER_BOUND_SCALE, Search, Snap, potential::Query};
    use crate::test_support::Network;

    struct Rng(u32);
    impl Rng {
        fn next(&mut self, n: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0 % n
        }
    }

    fn mixed_town(seed: u32, side: u32) -> Graph {
        let mut rng = Rng(seed);
        let nodes: Vec<[i32; 2]> = (0..side * side)
            .map(|i| {
                let (x, y) = ((i % side) as i32, (i / side) as i32);
                [-900_000_000 + x * 4500 + rng.next(900) as i32, 380_000_000 + y * 3500 + rng.next(900) as i32]
            })
            .collect();
        let mut n = Network::new(&nodes);
        for y in 0..side {
            for x in 0..side {
                let a = y * side + x;
                let mut link = |b: u32, rng: &mut Rng| {
                    if rng.next(11) == 0 {
                        return;
                    }
                    let s = n.edge(a, b);
                    match rng.next(6) {
                        0 => {
                            s.way.road_class = RoadClass::Primary as u8;
                            s.way.level = BUSY;
                        }
                        1 => {
                            s.way.road_class = RoadClass::Cycleway as u8;
                        }
                        2 => {
                            s.way.road_class = RoadClass::Secondary as u8;
                            s.way.level = BUSY;
                        }
                        _ => {}
                    }
                    if rng.next(4) == 0 {
                        s.area = crate::graph::AREA_PARK;
                    }
                };
                if x + 1 < side {
                    link(a + 1, &mut rng);
                }
                if y + 1 < side {
                    link(a + side, &mut rng);
                }
            }
        }
        n.build()
    }

    fn build_pool(g: &Graph, dir: &Path, entries: &[(&str, Params)]) -> Pool {
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).unwrap();
        let j = Junctions::of(g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &ord).unwrap();
        let hier = dir.join("town.swmap.hier");
        h.write(&hier, &serde_json::json!({"graph": stamp_of(g)})).unwrap();
        let (down, id) = (h.down(), h.id());
        for (name, p) in entries {
            let prof = weights::Profile::of(g, name, p);
            let c = weights::customize(g, &h, &down, &prof);
            weights::write(&weights::path_for(&hier, &prof), g, &id, &prof, &c, &serde_json::json!({})).unwrap();
        }
        Pool::load(&hier, g).unwrap()
    }

    fn snap_at(g: &Graph, edge: u32, frac: f64) -> Snap {
        let a = g.coord(g.edge_from(edge as usize));
        let b = g.coord(g.edge_to(edge as usize));
        Snap {
            edge,
            frac,
            point: [a[0] + (b[0] - a[0]) * frac, a[1] + (b[1] - a[1]) * frac],
            seg: 0,
            dist_m: 0.0,
            original: None,
            dir: None,
        }
    }

    #[test]
    fn multi_bound_potentials_are_strictly_admissible_and_exact_for_custom_profiles() {
        let g = mixed_town(0x51de_1234, 11);
        let safer = Params::builtin("safer", None).unwrap();
        let safer_1600 = Params {
            distance_influence: 1600.0,
            ..safer.clone()
        };
        let bike_blank = Params::builtin("bike-blank", None).unwrap();
        let walk_direct = Params::builtin("walk-direct", None).unwrap();
        let walk_chill = Params::builtin("walk-chill", None).unwrap();
        let walk_blank = Params::builtin("walk-blank", None).unwrap();
        let dir = std::env::temp_dir().join(format!("sidewinder-multibound-{}", std::process::id()));
        let pool = build_pool(
            &g,
            &dir,
            &[
                ("safer", safer.clone()),
                ("safer-at-1600", safer_1600),
                ("bike-blank", bike_blank),
                ("walk-direct", walk_direct),
                ("walk-chill", walk_chill),
                ("walk-blank", walk_blank),
            ],
        );

        // Built-ins and non-custom blends must never attach a secondary bound.
        assert!(pool.potentials_for(&g, &safer).unwrap().1.is_none());
        let retry_800 = Params {
            distance_influence: 800.0,
            detour_cap: 0.0,
            ..safer.clone()
        };
        let (blend_est, blend_sec) = pool.potentials_for(&g, &retry_800).unwrap();
        assert!(blend_est.is_blended());
        assert!(blend_est.potentials.is_mix2());
        assert!(blend_est.blend.is_none());
        assert_eq!((blend_est.divide, blend_est.per_m), (1.0, 0.0));
        assert!(blend_sec.is_none());

        // Custom profiles with complementary pool bounds attach a distinct secondary bound.
        let custom_cases: Vec<(&str, Params)> = vec![
            (
                "safer detour0.25+parks1.8",
                preferences::on(&safer, "Safer", r#"{"detour": 0.25, "parks": 1.8}"#).unwrap(),
            ),
            (
                "safer busy2+prim2",
                preferences::on(&safer, "Safer", r#"{"busy": 2.0, "primary": 2.0}"#).unwrap(),
            ),
            (
                "walk-blank parks2+busy0.3",
                preferences::on(&Params::builtin("walk-blank", None).unwrap(), "Blank", r#"{"parks": 2.0, "busy": 0.3}"#).unwrap(),
            ),
        ];

        let mut rng = Rng(0xbeef_cafe);
        let pairs: Vec<(Snap, Snap)> = (0..24)
            .map(|_| {
                (
                    snap_at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                    snap_at(&g, rng.next(g.n_edges() as u32), rng.next(11) as f64 / 10.0),
                )
            })
            .collect();

        let mut search = Search::new(&g);
        let mut q1 = Query::default();
        let mut q2 = Query::default();

        for (label, mut p) in custom_cases {
            p.custom = true;
            p.sides = false;
            let pair = pool.potentials_for(&g, &p).unwrap();
            let (ref e1, Some(ref e2)) = pair else {
                panic!("{label}: expected secondary certified bound");
            };
            assert!(!Arc::ptr_eq(&e1.potentials, &e2.potentials), "{label}: secondary must be distinct");
            assert!(e1.blend.is_none() && e2.blend.is_none());

            let plain = Metric::cached(&g, p.clone());
            let single = plain.clone().with_potential(Some(e1.clone()));
            let multi = plain.clone().with_potentials(Some(pair.clone()));
            assert!(multi.secondary_potential.is_some());

            for (idx, (src, dst)) in pairs.iter().enumerate() {
                let ref_route = search.route(&g, &plain, src, dst);
                let single_route = search.route(&g, &single, src, dst);
                let multi_route = search.route(&g, &multi, src, dst);
                assert_eq!(multi_route.is_some(), ref_route.is_some(), "{label} pair {idx}");
                assert_eq!(single_route.is_some(), ref_route.is_some(), "{label} pair {idx}");
                if let (Some(r), Some(s), Some(m)) = (ref_route, single_route, multi_route) {
                    let tol = 1e-4 * f64::from(r.weight).max(1.0);
                    assert!(
                        (f64::from(m.weight) - f64::from(r.weight)).abs() <= tol,
                        "{label} pair {idx}: multi {} vs plain {} (single {})",
                        m.weight,
                        r.weight,
                        s.weight
                    );
                }

                // Pointwise admissibility audit on first 3 destinations across every junction.
                if idx < 3 {
                    let et = dst.edge;
                    let part = |de: u32, share: f64| {
                        if plain.usable(de) {
                            (f64::from(plain.weight(de)) * share) as f32
                        } else {
                            f32::INFINITY
                        }
                    };
                    let seeds = [
                        (g.edge_from(et as usize), part(et * 2, dst.frac)),
                        (g.edge_to(et as usize), part(et * 2 + 1, 1.0 - dst.frac)),
                    ];
                    q1.prepare(&e1.potentials, &seeds);
                    q2.prepare(&e2.potentials, &seeds);
                    let last = f64::from(g.edge_len(et as usize));
                    for e in 0..g.n_edges() as u32 {
                        let v = g.edge_from(e as usize);
                        let rem = (crate::geo::haversine(g.coord(v), dst.point) - last).max(0.0) as f32;
                        let b1 = q1.get(&e1.potentials, v) / e1.divide + e1.per_m * rem;
                        let b2 = q2.get(&e2.potentials, v) / e2.divide + e2.per_m * rem;
                        let est = b1.max(b2) * LOWER_BOUND_SCALE;
                        if let Some(best) = search.route(&g, &plain, &snap_at(&g, e, 0.0), dst) {
                            assert!(
                                f64::from(est) <= f64::from(best.weight) * (1.0 + 1e-5) + 1e-4,
                                "{label} dst {idx} junction {v}: max(b1={b1}, b2={b2})*scale={est} > true {}",
                                best.weight
                            );
                        }
                    }
                }
            }
        }
        // Forced-widening test: an overlay penalty barrier pushes true route cost
        // well past both bounded cutoffs (`widen_1` and `widen_2`), verifying exact
        // optimal route fidelity through multi-bound widening.
        let mut p_widen = preferences::on(&safer, "Safer", r#"{"detour": 0.25, "parks": 1.8}"#).unwrap();
        p_widen.custom = true;
        let pair = pool.potentials_for(&g, &p_widen).unwrap();
        assert!(pair.1.is_some());
        let barrier = Arc::new(crate::cost::Overlay::new((0..g.n_edges() as u32).step_by(2).map(|e| (e, 5000.0)).collect()));
        let plain = Metric::cached(&g, p_widen.clone()).with_overlay(barrier.clone());
        let multi = plain.clone().with_potentials(Some(pair));
        for (idx, (src, dst)) in pairs.iter().take(10).enumerate() {
            let r = search.route(&g, &plain, src, dst);
            let m = search.route(&g, &multi, src, dst);
            assert_eq!(m.is_some(), r.is_some(), "widening pair {idx}");
            if let (Some(r), Some(m)) = (r, m) {
                let tol = 1e-4 * f64::from(r.weight).max(1.0);
                assert!(
                    (f64::from(m.weight) - f64::from(r.weight)).abs() <= tol,
                    "widening pair {idx}: {} vs {}",
                    m.weight,
                    r.weight
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn origin_gate_regimes_forced_widening_and_route_passing_stay_exact() {
        let g = mixed_town(0x7711_3355, 11);
        let safer = Params::builtin("safer", None).unwrap();
        let dir = std::env::temp_dir().join(format!("sidewinder-regimes-{}", std::process::id()));
        let pool = build_pool(&g, &dir, &[("safer", safer.clone())]);
        let pots = pool.profiles[0].potentials.clone();

        // Custom profile whose true costs are bounded by `safer / 1.5` (every
        // divisor >= 1.5 is strictly admissible and <= 4.0 keeps bounded cutoffs).
        let mut p = preferences::on(&safer, "Safer", r#"{"parks": 1.5}"#).unwrap();
        p.custom = true;
        let plain = Metric::cached(&g, p.clone());
        let barrier = Arc::new(crate::cost::Overlay::new((0..g.n_edges() as u32).map(|e| (e, 5000.0)).collect()));
        let plain_barrier = plain.clone().with_overlay(barrier.clone());

        let est = |divide: f32| Estimate {
            potentials: pots.clone(),
            divide,
            per_m: 0.0,
            blend: None,
        };
        // Three explicit origin-gate regimes by controlled `b2(src) / b1(src)` ratio:
        // - SkipSecondary: 1.5 / 3.0 = 0.50 (< 0.95)
        // - Max:           1.6 / 1.5 = 1.07 (in [0.95, 1.25])
        // - OnlySecondary: 3.0 / 1.5 = 2.00 (> 1.25, `widen_1 = INF`, finite `widen_2`)
        let regimes = [
            ("skip_secondary", est(1.5), est(3.0)),
            ("max_both", est(1.6), est(1.5)),
            ("only_secondary", est(3.0), est(1.5)),
        ];

        let mut rng = Rng(0x2468_ace1);
        let pairs: Vec<(Snap, Snap)> = (0..12)
            .map(|_| (snap_at(&g, rng.next(g.n_edges() as u32), 0.3), snap_at(&g, rng.next(g.n_edges() as u32), 0.7)))
            .collect();

        let mut search = Search::new(&g);
        let mut q2 = Query::default();
        let mut verified_only_secondary_widening = 0usize;

        for (label, e1, e2) in &regimes {
            let guided = plain.clone().with_potentials(Some((e1.clone(), Some(e2.clone()))));
            let guided_barrier = plain_barrier.clone().with_potentials(Some((e1.clone(), Some(e2.clone()))));
            assert!(guided.secondary_potential.is_some());

            for (idx, (src, dst)) in pairs.iter().enumerate() {
                for (tag, ref_m, test_m) in [("plain", &plain, &guided), ("barrier", &plain_barrier, &guided_barrier)] {
                    let expected = search.route(&g, ref_m, src, dst);
                    let got = search.route(&g, test_m, src, dst);
                    assert_eq!(got.is_some(), expected.is_some(), "{label} {tag} pair {idx}");
                    if let (Some(r), Some(m)) = (expected, got) {
                        let tol = 1e-4 * f64::from(r.weight).max(1.0);
                        assert!(
                            (f64::from(m.weight) - f64::from(r.weight)).abs() <= tol,
                            "{label} {tag} pair {idx}: got {} vs expected {}",
                            m.weight,
                            r.weight
                        );
                        // Confirm `OnlySecondary` actually triggered `widen_2` under the barrier.
                        if *label == "only_secondary" && tag == "barrier" && src.edge != dst.edge {
                            let et = dst.edge;
                            let part = |de: u32, share: f64| {
                                if ref_m.usable(de) {
                                    (f64::from(ref_m.weight(de)) * share) as f32
                                } else {
                                    f32::INFINITY
                                }
                            };
                            let seeds = [
                                (g.edge_from(et as usize), part(et * 2, dst.frac)),
                                (g.edge_to(et as usize), part(et * 2 + 1, 1.0 - dst.frac)),
                            ];
                            let from = [g.edge_from(src.edge as usize), g.edge_to(src.edge as usize)];
                            q2.prepare_bounded(&e2.potentials, &from, &seeds, 2.0 * e2.divide, 600.0 * e2.divide);
                            let widen_2 = q2.cutoff() / e2.divide * LOWER_BOUND_SCALE;
                            if r.weight > widen_2 && widen_2.is_finite() {
                                verified_only_secondary_widening += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(
            verified_only_secondary_widening > 0,
            "expected OnlySecondary forced-widening barrier to exceed widen_2"
        );

        // Staged pass-by routing (`Search::route_passing`) across all three regimes.
        let snapper = crate::snap::Snapper::new(&g);
        let mid_a = g.coord(g.edge_from(g.n_edges() / 3));
        let mid_b = g.coord(g.edge_from(2 * g.n_edges() / 3));
        let pass_a = crate::pass::Pass::near(&snapper, &g, &plain, mid_a, 80.0);
        let pass_b = crate::pass::Pass::near(&snapper, &g, &plain, mid_b, 80.0);
        assert!(!pass_a.is_empty() && !pass_b.is_empty());

        for points in [vec![pass_a.clone()], vec![pass_a, pass_b]] {
            let passes = crate::pass::Passes::new(points);
            for (label, e1, e2) in &regimes {
                let guided = plain.clone().with_potentials(Some((e1.clone(), Some(e2.clone()))));
                for (idx, (src, dst)) in pairs.iter().take(6).enumerate() {
                    let expected = search.route_passing(&g, &plain, src, dst, &passes);
                    let got = search.route_passing(&g, &guided, src, dst, &passes);
                    assert_eq!(got.is_some(), expected.is_some(), "route_passing {label} pair {idx}");
                    if let (Some(r), Some(m)) = (expected, got) {
                        let tol = 1e-4 * f64::from(r.weight).max(1.0);
                        assert!(
                            (f64::from(m.weight) - f64::from(r.weight)).abs() <= tol,
                            "route_passing {label} pair {idx}: got {} vs expected {}",
                            m.weight,
                            r.weight
                        );
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serving_hier_pool_loads_weights_refuses_tt_and_counts_zero_down_bytes() {
        let g = mixed_town(0x51de_9876, 9);
        let safer = Params::builtin("safer", None).unwrap();
        let direct = Params::builtin("direct", None).unwrap();
        let dir = std::env::temp_dir().join(format!("sidewinder-serving-pool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let full_dir = dir.join("full");
        let serv_dir = dir.join("serving");
        std::fs::create_dir_all(&full_dir).unwrap();
        std::fs::create_dir_all(&serv_dir).unwrap();

        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let id = h.id();
        let meta = serde_json::json!({"graph": stamp_of(&g)});

        let full_hier = full_dir.join("town.swmap.hier");
        let serv_hier = serv_dir.join("town.swmap.hier");
        h.write_with_down(&down, &full_hier, &meta).unwrap();
        h.write_serving(&serv_hier, &meta).unwrap();

        for (name, p) in [("safer", &safer), ("direct", &direct)] {
            let prof = weights::Profile::of(&g, name, p);
            let c = weights::customize(&g, &h, &down, &prof);
            weights::write(&weights::path_for(&full_hier, &prof), &g, &id, &prof, &c, &serde_json::json!({})).unwrap();
            weights::write(&weights::path_for(&serv_hier, &prof), &g, &id, &prof, &c, &serde_json::json!({})).unwrap();
        }

        // Before adding .tt sidecars, compare pool.bytes(): serving pool has exact 0 down bytes.
        let full_no_tt = Pool::load(&full_hier, &g).unwrap();
        let serv_no_tt = Pool::load(&serv_hier, &g).unwrap();
        assert!(full_no_tt.has_down());
        assert!(!serv_no_tt.has_down());
        assert!(serv_no_tt.down.is_none());
        assert_eq!(serv_no_tt.id, full_no_tt.id);
        assert_eq!(serv_no_tt.profiles.len(), 2);
        assert!(serv_no_tt.refused.is_empty(), "{:?}", serv_no_tt.refused);
        let down_bytes = 4 * (down.first.len() + down.head.len() + down.arc.len());
        assert_eq!(full_no_tt.bytes() - serv_no_tt.bytes(), down_bytes);

        // Add a turn-table sidecar beside both hierarchies.
        let tt_prof = turn_table::Profile::of(&g, "safer", &safer).unwrap();
        let tt_c = turn_table::customize(&g, &h, &down, &tt_prof);
        turn_table::write(&turn_table::path_for(&full_hier, &tt_prof), &g, &id, &tt_prof, &tt_c, &serde_json::json!({})).unwrap();
        turn_table::write(&turn_table::path_for(&serv_hier, &tt_prof), &g, &id, &tt_prof, &tt_c, &serde_json::json!({})).unwrap();

        let full_with_tt = Pool::load(&full_hier, &g).unwrap();
        assert_eq!(full_with_tt.turn_tables.len(), 1);
        assert!(full_with_tt.refused.is_empty(), "{:?}", full_with_tt.refused);

        // Serving pool refuses `.tt` cleanly without panicking and without building `order`.
        let serv_with_tt = Pool::load(&serv_hier, &g).unwrap();
        assert!(!serv_with_tt.has_down());
        assert_eq!(serv_with_tt.profiles.len(), 2);
        assert!(serv_with_tt.turn_tables.is_empty());
        assert!(serv_with_tt.order.get().is_none());
        assert_eq!(serv_with_tt.order_bytes(), 0);
        assert_eq!(serv_with_tt.refused.len(), 1);
        assert!(
            serv_with_tt.refused[0].contains("no downward topology") && serv_with_tt.refused[0].contains("--no-down"),
            "unexpected refusal: {:?}",
            serv_with_tt.refused
        );
        assert_eq!(serv_with_tt.bytes(), serv_no_tt.bytes());

        // Routing answers with serving pool potentials are bit-identical to full pool potentials.
        let mut rng = Rng(0x1357_9bdf);
        let mut search = Search::new(&g);
        for p in [&safer, &direct] {
            let m_full = Metric::cached(&g, p.clone()).with_potential(full_no_tt.potential_for(&g, p));
            let m_serv = Metric::cached(&g, p.clone()).with_potential(serv_with_tt.potential_for(&g, p));
            assert!(m_full.potential.is_some() && m_serv.potential.is_some());
            for _ in 0..16 {
                let src = snap_at(&g, rng.next(g.n_edges() as u32), 0.25);
                let dst = snap_at(&g, rng.next(g.n_edges() as u32), 0.75);
                let r1 = search.route(&g, &m_full, &src, &dst);
                let r2 = search.route(&g, &m_serv, &src, &dst);
                assert_eq!(r1.is_some(), r2.is_some());
                if let (Some(a), Some(b)) = (r1, r2) {
                    assert_eq!(a.des, b.des);
                    assert_eq!(a.weight.to_bits(), b.weight.to_bits());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dynamic_turn_table_hot_load_populates_order_respects_custom_only_and_bytes() {
        let g = mixed_town(0x4242_1337, 9);
        let dir = std::env::temp_dir().join(format!("sidewinder-pool-dyn-tt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let full_dir = dir.join("full");
        let serv_dir = dir.join("serv");
        let dyn_dir = dir.join("dyn");
        std::fs::create_dir_all(&full_dir).unwrap();
        std::fs::create_dir_all(&serv_dir).unwrap();
        std::fs::create_dir_all(&dyn_dir).unwrap();

        let safer = Params::builtin("safer", None).unwrap();
        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let id = h.id();
        let meta = serde_json::json!({"graph": stamp_of(&g)});

        let full_hier = full_dir.join("town.swmap.hier");
        let serv_hier = serv_dir.join("town.swmap.hier");
        h.write_with_down(&down, &full_hier, &meta).unwrap();
        h.write_serving(&serv_hier, &meta).unwrap();
        let wp = weights::Profile::of(&g, "safer", &safer);
        let wc = weights::customize(&g, &h, &down, &wp);
        weights::write(&weights::path_for(&full_hier, &wp), &g, &id, &wp, &wc, &serde_json::json!({})).unwrap();
        weights::write(&weights::path_for(&serv_hier, &wp), &g, &id, &wp, &wc, &serde_json::json!({})).unwrap();

        // Pool starts with 0 static `.tt` sidecars, so `pool.order` is initially unpopulated.
        let pool = Pool::load(&full_hier, &g).unwrap();
        assert!(pool.turn_tables.is_empty());
        assert!(pool.order.get().is_none());
        let base_bytes = pool.bytes();

        // Build a custom profile `.tt` file outside the hierarchy directory.
        let mut p_custom = preferences::on(&safer, "Safer", r#"{"parks": 2.0, "busy": 0.4}"#).unwrap();
        p_custom.custom = true;
        let tp = turn_table::Profile::of(&g, "custom", &p_custom).unwrap();
        let tc = turn_table::customize(&g, &h, &down, &tp);
        let tt_path = dyn_dir.join(format!("{}.tt", tp.key_hash()));
        turn_table::write(&tt_path, &g, &id, &tp, &tc, &serde_json::json!({})).unwrap();

        // `--no-down` pool refuses `load_turn_table`.
        let serv_pool = Pool::load(&serv_hier, &g).unwrap();
        assert!(serv_pool.load_turn_table(&tt_path, &g).is_err());

        // Full pool loads `.tt` and eagerly populates `pool.order` on the calling thread.
        let loaded = Arc::new(pool.load_turn_table(&tt_path, &g).unwrap());
        assert!(pool.order.get().is_some(), "load_turn_table must populate pool.order");
        let tt_bytes = loaded.table.bytes();
        let key_hash = loaded.key_hash.clone();

        pool.insert_turn_table(loaded);
        assert!(pool.turn_table_for(&g, &p_custom).is_some());
        assert!(!pool.has_static_turn_table(&g, &p_custom));
        assert_eq!(pool.bytes(), base_bytes + pool.order_bytes() + tt_bytes);

        // Non-custom Params (`custom: false`) MUST NEVER attach a dynamic turn-table!
        let mut p_non_custom = p_custom.clone();
        p_non_custom.custom = false;
        assert!(pool.turn_table_for(&g, &p_non_custom).is_none());

        // Detaching removes it cleanly and restores `pool.bytes()`.
        let removed = pool.remove_turn_table(&key_hash);
        assert!(removed.is_some());
        assert!(pool.turn_table_for(&g, &p_custom).is_none());
        assert_eq!(pool.bytes(), base_bytes + pool.order_bytes());
        drop(removed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dual_format_pool_loads_v1_and_v2_and_serving_hier_loads_v2_without_order() {
        let g = mixed_town(0x5722_0002, 9);
        let safer = Params::builtin("safer", None).unwrap();
        let direct = Params::builtin("direct", None).unwrap();
        let dir = std::env::temp_dir().join(format!("sidewinder-pool-dual-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let full_dir = dir.join("full");
        let serv_dir = dir.join("serv");
        let dyn_dir = dir.join("dyn");
        std::fs::create_dir_all(&full_dir).unwrap();
        std::fs::create_dir_all(&serv_dir).unwrap();
        std::fs::create_dir_all(&dyn_dir).unwrap();

        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let id = h.id();
        let meta = serde_json::json!({"graph": stamp_of(&g)});

        let full_hier = full_dir.join("town.swmap.hier");
        let serv_hier = serv_dir.join("town.swmap.hier");
        h.write_with_down(&down, &full_hier, &meta).unwrap();
        h.write_serving(&serv_hier, &meta).unwrap();

        // Build V1 `safer` sidecar beside `full.hier`.
        let tp_safer = turn_table::Profile::of(&g, "safer", &safer).unwrap();
        let tc_safer = turn_table::customize(&g, &h, &down, &tp_safer);
        turn_table::write(
            &turn_table::path_for(&full_hier, &tp_safer),
            &g,
            &id,
            &tp_safer,
            &tc_safer,
            &serde_json::json!({}),
        )
        .unwrap();

        // Build V2 `direct` sidecars beside BOTH `full.hier` and `serv.hier`.
        let tp_direct = turn_table::Profile::of(&g, "direct", &direct).unwrap();
        let v2_opts = turn_table::StreamOptions {
            spill_parent: Some(&dir),
            existing_order: Some(&ord),
            format: turn_table::TtFormat::V2 { hot_min: 4 },
            ..Default::default()
        };
        turn_table::customize_to_file_with_options(
            &turn_table::path_for(&full_hier, &tp_direct),
            &g,
            &h,
            &id,
            &tp_direct,
            &v2_opts,
            &serde_json::json!({}),
            &|| false,
        )
        .unwrap()
        .unwrap();
        turn_table::customize_to_file_with_options(
            &turn_table::path_for(&serv_hier, &tp_direct),
            &g,
            &h,
            &id,
            &tp_direct,
            &v2_opts,
            &serde_json::json!({}),
            &|| false,
        )
        .unwrap()
        .unwrap();

        // 1. Full pool loads BOTH SWTTCH01 (`safer`) and SWTTCH02 (`direct`) sidecars cleanly.
        let full_pool = Pool::load(&full_hier, &g).unwrap();
        assert!(full_pool.has_down());
        assert_eq!(full_pool.turn_tables.len(), 2);
        assert!(full_pool.refused.is_empty(), "{:?}", full_pool.refused);
        let tt_v1 = full_pool.turn_table_for(&g, &safer).expect("V1 safer must load");
        let tt_v2 = full_pool.turn_table_for(&g, &direct).expect("V2 direct must load");
        assert_eq!(tt_v1.format_version(), 1);
        assert_eq!(tt_v2.format_version(), 2);
        assert!(full_pool.order.get().is_some(), "V1 sidecar requires pool.order");

        // `is_mapping_shared` works accurately for V2.
        assert!(!tt_v2.is_mapping_shared());
        let held = Arc::clone(tt_v2.mapping().expect("V2 mapping"));
        assert!(tt_v2.is_mapping_shared());
        drop(held);
        assert!(!tt_v2.is_mapping_shared());

        // 2. `--no-down` serving pool loads SWTTCH02 cleanly WITHOUT populating `pool.order`!
        let serv_pool = Pool::load(&serv_hier, &g).unwrap();
        assert!(!serv_pool.has_down());
        assert!(serv_pool.down.is_none());
        assert_eq!(serv_pool.turn_tables.len(), 1);
        assert!(serv_pool.refused.is_empty(), "{:?}", serv_pool.refused);
        assert!(serv_pool.order.get().is_none(), "pure-V2 pool must NOT allocate pool.order");
        assert_eq!(serv_pool.order_bytes(), 0);
        let serv_tt = serv_pool.turn_table_for(&g, &direct).expect("V2 direct must load on --no-down pool");
        assert_eq!(serv_tt.format_version(), 2);
        assert!(serv_tt.down.is_none());

        // 3. Dynamic `load_turn_table` on `--no-down` pool accepts V2 without populating `pool.order`.
        let mut p_custom = preferences::on(&safer, "Safer", r#"{"parks": 1.8}"#).unwrap();
        p_custom.custom = true;
        let tp_custom = turn_table::Profile::of(&g, "custom", &p_custom).unwrap();
        let dyn_v2_path = dyn_dir.join(format!("{}.tt", tp_custom.key_hash()));
        turn_table::customize_to_file_with_options(&dyn_v2_path, &g, &h, &id, &tp_custom, &v2_opts, &serde_json::json!({}), &|| false)
            .unwrap()
            .unwrap();
        let dyn_loaded = Arc::new(serv_pool.load_turn_table(&dyn_v2_path, &g).unwrap());
        assert_eq!(dyn_loaded.table.format_version(), 2);
        assert!(serv_pool.order.get().is_none(), "dynamic V2 load must NOT populate pool.order");
        serv_pool.insert_turn_table(dyn_loaded);
        assert!(serv_pool.turn_table_for(&g, &p_custom).is_some());

        // 4. V2 query, SharedForwardQuery, and RPHAST on `--no-down` serving pool
        //    succeed directly matching A* without ever populating `pool.order`.
        let m_base = Metric::cached(&g, direct.clone());
        let m_v2 = m_base.clone().with_turn_table(Some(Arc::clone(&serv_tt)));
        let src = snap_at(&g, 0, 0.25);
        let dst = snap_at(&g, (g.n_edges() - 1) as u32, 0.75);
        let mut s_astar = crate::search::Search::new(&g);
        let want = s_astar.route(&g, &m_base, &src, &dst).expect("A* route");
        let mut q = turn_table::Query::default();
        let ctrl = crate::search::SearchControl::default();
        match q.route(&serv_tt, &g, &m_v2, &src, &dst, &ctrl) {
            turn_table::QueryResult::Found(got) => {
                assert!(
                    (got.weight - want.weight).abs() <= want.weight.abs() * 1e-4 + 1e-3,
                    "V2 weight {} vs A* {}",
                    got.weight,
                    want.weight
                );
                assert!(!got.des.is_empty());
            }
            other => panic!("expected V2 Found route, got {:?}", std::mem::discriminant(&other)),
        }
        let mut shared = turn_table::SharedForwardQuery::default();
        let mut shared_cells = vec![turn_table::MatrixCell::Unreachable; 1];
        shared.one_to_many(&serv_tt, &g, &m_v2, &src, &[dst], &ctrl, &mut shared_cells).unwrap();
        match shared_cells[0] {
            turn_table::MatrixCell::Reached { cost, .. } => {
                assert!((cost - want.weight).abs() <= want.weight.abs() * 1e-4 + 1e-3);
            }
            other => panic!("expected V2 SharedForwardQuery Reached, got {other:?}"),
        }
        let sel = turn_table::TurnTableTargetSelection::new(&serv_tt, &g, &m_v2, &[dst], &ctrl).unwrap();
        let mut rphast = turn_table::TurnTableRphastQuery::default();
        let (mat, _) = rphast.many_to_many(&serv_tt, &g, &m_v2, &sel, &[src], &ctrl).unwrap();
        match mat[0] {
            turn_table::MatrixCell::Reached { cost, .. } => {
                assert!((cost - want.weight).abs() <= want.weight.abs() * 1e-4 + 1e-3);
            }
            other => panic!("expected V2 RPHAST Reached, got {other:?}"),
        }
        assert!(
            serv_pool.order.get().is_none(),
            "V2 query/shared/rphast on --no-down pool must not populate pool.order"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_weights_load_and_lose_tie_break_to_turn_split_and_car_knobs_are_enforced() {
        use crate::car::CarWay;
        use serde_json::json;

        let mut g = mixed_town(0x51de_9876, 8);
        let car_ways: Vec<CarWay> = (0..g.n_ways())
            .map(|_| CarWay {
                fwd: 50,
                bwd: 50,
                flags: 0,
                _pad: 0,
            })
            .collect();
        g.car_ways = car_ways.leak();

        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let id = h.id();

        let safer = Params::builtin("safer", None).unwrap();
        let safer_1600 = Params {
            distance_influence: 1600.0,
            ..safer.clone()
        };
        let safer_800 = Params {
            distance_influence: 800.0,
            detour_cap: 0.0,
            ..safer.clone()
        };
        let car = Params::builtin("car", None).unwrap();
        let car_no_hw = Params::builtin("car-no-highways", None).unwrap();
        let safer_cargo = Params::builtin("safer", Some(r#"{"cargo": true}"#)).unwrap();

        let legacy_profile = |name: &str, p: &Params| {
            let mut prof = weights::Profile::of(&g, name, p);
            prof.turn_split = false;
            if prof.params.is_car() {
                prof.least_turn = false;
                prof.car_knobs = None;
            }
            prof
        };

        // 1. Legacy-only pool (no `"turn_split"` in key, car `least_turn: false`):
        //    loads cleanly, stays admissible, blends legacy rungs, and matches Dijkstra.
        let dir_legacy = std::env::temp_dir().join(format!("sidewinder-legacy-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_legacy);
        std::fs::create_dir_all(&dir_legacy).unwrap();
        let hier_legacy = dir_legacy.join("town.swmap.hier");
        h.write(&hier_legacy, &json!({"graph": stamp_of(&g)})).unwrap();
        for (name, p) in [("safer", &safer), ("safer-at-1600", &safer_1600), ("car", &car)] {
            let lp = legacy_profile(name, p);
            assert!(lp.key().get("turn_split").is_none());
            assert!(lp.key().get("car_knobs").is_none());
            let c = weights::customize(&g, &h, &down, &lp);
            weights::write(&weights::path_for(&hier_legacy, &lp), &g, &id, &lp, &c, &json!({})).unwrap();
        }
        let legacy_pool = Pool::load(&hier_legacy, &g).unwrap();
        assert!(legacy_pool.refused.is_empty(), "{:?}", legacy_pool.refused);
        assert_eq!(legacy_pool.profiles.len(), 3);
        assert!(legacy_pool.profiles.iter().all(|x| !x.turn_split));
        let leg_safer_est = legacy_pool.potential_for(&g, &safer).unwrap();
        assert_eq!((leg_safer_est.divide, leg_safer_est.per_m), (1.0, 0.0));
        assert!(leg_safer_est.blend.is_none());
        let leg_blend = legacy_pool.potential_for(&g, &safer_800).unwrap();
        assert!(leg_blend.is_blended(), "pure legacy pool must keep blending legacy rungs");
        assert!(leg_blend.potentials.is_mix2());
        let leg_car_est = legacy_pool.potential_for(&g, &car).unwrap();
        assert_eq!((leg_car_est.divide, leg_car_est.per_m), (1.0, 0.0));

        // Verify legacy pool search matches exact Dijkstra.
        let mut search = Search::new(&g);
        let src = snap_at(&g, 0, 0.25);
        let dst = snap_at(&g, (g.n_edges() - 1) as u32, 0.75);
        for (p, est) in [(&safer, leg_safer_est), (&safer_800, leg_blend), (&car, leg_car_est)] {
            let mut plain = Metric::lazy(&g, p.clone());
            plain.min_per_m = 0.0;
            let guided = Metric::lazy(&g, p.clone()).with_potential(Some(est));
            let r_plain = search.route(&g, &plain, &src, &dst).unwrap();
            let r_guided = search.route(&g, &guided, &src, &dst).unwrap();
            assert!((r_plain.weight - r_guided.weight).abs() <= r_plain.weight * 1e-4 + 1e-3);
        }

        // 2. Mixed pool (one legacy `turn_split: false` rung + one new `turn_split: true` rung):
        //    `Pool::blend` must NEVER blend a legacy rung with a split-turn rung!
        let dir_mixed = std::env::temp_dir().join(format!("sidewinder-mixed-blend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_mixed);
        std::fs::create_dir_all(&dir_mixed).unwrap();
        let hier_mixed = dir_mixed.join("town.swmap.hier");
        h.write(&hier_mixed, &json!({"graph": stamp_of(&g)})).unwrap();
        let lp_safer = legacy_profile("safer", &safer);
        let np_1600 = weights::Profile::of(&g, "safer-at-1600", &safer_1600);
        for prof in [&lp_safer, &np_1600] {
            let c = weights::customize(&g, &h, &down, prof);
            weights::write(&weights::path_for(&hier_mixed, prof), &g, &id, prof, &c, &json!({})).unwrap();
        }
        let mixed_pool = Pool::load(&hier_mixed, &g).unwrap();
        assert!(mixed_pool.refused.is_empty(), "{:?}", mixed_pool.refused);
        let mixed_est = mixed_pool.potential_for(&g, &safer_800).unwrap();
        assert!(
            mixed_est.blend.is_none(),
            "must never blend legacy turn_split:false rung with turn_split:true rung"
        );

        // 3. Coexisting legacy + new files beside `.hier`: both load, and `turn_split: true`
        //    wins exact matches, fallback tie-breaks, and blends.
        for (name, p) in [("safer", &safer), ("safer-at-1600", &safer_1600), ("car", &car)] {
            let np = weights::Profile::of(&g, name, p);
            assert!(np.turn_split);
            assert_eq!(np.car_knobs.is_some(), p.is_car());
            let c = weights::customize(&g, &h, &down, &np);
            weights::write(&weights::path_for(&hier_legacy, &np), &g, &id, &np, &c, &json!({})).unwrap();
        }
        let both_pool = Pool::load(&hier_legacy, &g).unwrap();
        assert!(both_pool.refused.is_empty(), "{:?}", both_pool.refused);
        assert_eq!(both_pool.profiles.len(), 6, "both legacy and split-turn files must coexist");

        let find_pooled = |pot: &Arc<Potentials>| both_pool.profiles.iter().find(|x| Arc::ptr_eq(&x.potentials, pot)).unwrap();
        // Exact matches pick turn_split: true.
        assert!(find_pooled(&both_pool.potential_for(&g, &safer).unwrap().potentials).turn_split);
        assert!(find_pooled(&both_pool.potential_for(&g, &car).unwrap().potentials).turn_split);
        assert!(find_pooled(&both_pool.potential_for(&g, &car).unwrap().potentials).least_turn);
        // Fallback tie-breaks on equal (divide, per_m) prefer turn_split: true over false.
        assert!(find_pooled(&both_pool.potential_for(&g, &safer_cargo).unwrap().potentials).turn_split);
        assert!(find_pooled(&both_pool.potential_for(&g, &car_no_hw).unwrap().potentials).turn_split);
        // Blends pick the new turn_split: true pair.
        let both_blend = both_pool.potential_for(&g, &safer_800).unwrap();
        assert!(both_blend.potentials.is_mix2());
        let matched: Vec<&Pooled> = both_pool.profiles.iter().filter(|x| both_blend.potentials.references(&x.potentials)).collect();
        assert_eq!(matched.len(), 2);
        assert!(matched.iter().all(|x| x.turn_split));

        // 4. Malformed / mismatched `car_knobs` and invalid `turn_split` metadata are refused.
        let dir_bad = std::env::temp_dir().join(format!("sidewinder-bad-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_bad);
        std::fs::create_dir_all(&dir_bad).unwrap();
        let hier_bad = dir_bad.join("town.swmap.hier");
        h.write(&hier_bad, &json!({"graph": stamp_of(&g)})).unwrap();
        let car_prof = weights::Profile::of(&g, "car", &car);
        let car_cust = weights::customize(&g, &h, &down, &car_prof);
        let write_tampered = |hex: &str, key_override: serde_json::Value| {
            let path = dir_bad.join(format!("town.swmap.hier.{hex}"));
            let meta = json!({
                "format": weights::FORMAT,
                "profile": "car",
                "key": key_override,
                "key_hash": hex,
                "stamp": weights::stamp_for_profile(&g, &id, false),
                "rider_ends": serde_json::Value::Null,
                "encoding": "u16",
                "arcs": car_cust.up.len(),
                "counts": car_cust.counts,
            });
            let meta_bytes = serde_json::to_vec(&meta).unwrap();
            crate::sections::write_atomic(
                &path,
                weights::MAGIC,
                &[
                    ("graph_id", &g.graph_id),
                    ("up", bytemuck::cast_slice(&car_cust.up)),
                    ("down", bytemuck::cast_slice(&car_cust.down)),
                    ("meta", &meta_bytes),
                ],
            )
            .unwrap();
        };
        let active_knobs = *crate::car::knobs();
        let diff_knobs = crate::car::Knobs {
            signal: active_knobs.signal + 3.0,
            ..active_knobs
        };
        let neg_knobs = crate::car::Knobs { turn: -1.0, ..active_knobs };
        // Missing car_knobs on car least_turn:true
        write_tampered(
            "0000000000000001",
            json!({"params": car_prof.params, "least_turn": true, "opened": false, "turn_split": true}),
        );
        // Mismatched car_knobs on car least_turn:true
        write_tampered(
            "0000000000000002",
            json!({"params": car_prof.params, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": diff_knobs}),
        );
        // Negative car_knobs on car least_turn:true
        write_tampered(
            "0000000000000003",
            json!({"params": car_prof.params, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": neg_knobs}),
        );
        // turn_split:true with least_turn:false
        write_tampered(
            "0000000000000004",
            json!({"params": car_prof.params, "least_turn": false, "opened": false, "turn_split": true}),
        );
        // Unexpected car_knobs when least_turn:false
        write_tampered(
            "0000000000000005",
            json!({"params": car_prof.params, "least_turn": false, "opened": false, "car_knobs": active_knobs}),
        );
        // Empty car_knobs object (`#[serde(default)]` must not silently fill defaults)
        write_tampered(
            "0000000000000006",
            json!({"params": car_prof.params, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": {}}),
        );
        // Partial car_knobs object
        write_tampered(
            "0000000000000007",
            json!({"params": car_prof.params, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": {"signal": active_knobs.signal}}),
        );
        // Unknown extra field inside car_knobs
        let mut extra_knobs = serde_json::to_value(active_knobs).unwrap();
        extra_knobs["future_knob"] = json!(1.0);
        write_tampered(
            "0000000000000008",
            json!({"params": car_prof.params, "least_turn": true, "opened": false, "turn_split": true, "car_knobs": extra_knobs}),
        );
        // Walking profile with least_turn:true (must never bound a sided walk)
        let walk_prof = weights::Profile::of(&g, "walk-direct", &Params::builtin("walk-direct", None).unwrap());
        let write_tampered_walk = |hex: &str, key_override: serde_json::Value| {
            let path = dir_bad.join(format!("town.swmap.hier.{hex}"));
            let meta = json!({
                "format": weights::FORMAT,
                "profile": "walk-direct",
                "key": key_override,
                "key_hash": hex,
                "stamp": weights::stamp_for_profile(&g, &id, false),
                "rider_ends": {"rules": crate::rider_ends::RULES},
                "encoding": "u16",
                "arcs": car_cust.up.len(),
                "counts": car_cust.counts,
            });
            let meta_bytes = serde_json::to_vec(&meta).unwrap();
            crate::sections::write_atomic(
                &path,
                weights::MAGIC,
                &[
                    ("graph_id", &g.graph_id),
                    ("up", bytemuck::cast_slice(&car_cust.up)),
                    ("down", bytemuck::cast_slice(&car_cust.down)),
                    ("meta", &meta_bytes),
                ],
            )
            .unwrap();
        };
        write_tampered_walk("0000000000000009", json!({"params": walk_prof.params, "least_turn": true, "opened": true}));
        write_tampered_walk(
            "000000000000000a",
            json!({"params": walk_prof.params, "least_turn": true, "opened": true, "turn_split": true}),
        );

        let bad_pool = Pool::load(&hier_bad, &g).unwrap();
        assert!(bad_pool.profiles.is_empty(), "all 10 tampered files must be refused");
        assert_eq!(bad_pool.refused.len(), 10, "{:?}", bad_pool.refused);

        let _ = std::fs::remove_dir_all(&dir_legacy);
        let _ = std::fs::remove_dir_all(&dir_mixed);
        let _ = std::fs::remove_dir_all(&dir_bad);
    }

    #[test]
    fn order_if_loaded_tracks_v1_vs_v2_and_customize_basic_matches_customize() {
        let g = mixed_town(0x51de_9876, 9);
        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &ord).unwrap();
        let down = h.down();
        let safer = Params::builtin("safer", None).unwrap();
        let prof = weights::Profile::of(&g, "safer", &safer);
        let c_with_down = weights::customize(&g, &h, &down, &prof);
        let c_basic = weights::customize_basic(&g, &h, &prof);
        assert_eq!(c_basic.up, c_with_down.up);
        assert_eq!(c_basic.down, c_with_down.down);
        assert_eq!(c_basic.counts, c_with_down.counts);

        let dir = std::env::temp_dir().join(format!("sidewinder-order-if-loaded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hier = dir.join("town.swmap.hier");
        h.write_with_down(&down, &hier, &serde_json::json!({"graph": stamp_of(&g)})).unwrap();
        let id = h.id();
        weights::write(&weights::path_for(&hier, &prof), &g, &id, &prof, &c_basic, &serde_json::json!({})).unwrap();

        let pool_empty = Pool::load(&hier, &g).unwrap();
        assert!(pool_empty.order_if_loaded().is_none());
        assert_eq!(pool_empty.order_bytes(), 0);

        let tt_prof = turn_table::Profile::of(&g, "safer", &safer).unwrap();
        let tt_path = turn_table::path_for(&hier, &tt_prof);
        let v2_opts = turn_table::StreamOptions {
            format: turn_table::TtFormat::V2 { hot_min: 4 },
            ..turn_table::StreamOptions::default()
        };
        turn_table::customize_to_file_with_options(&tt_path, &g, &h, &id, &tt_prof, &v2_opts, &serde_json::json!({}), &|| false)
            .unwrap()
            .unwrap();
        let pool_v2 = Pool::load(&hier, &g).unwrap();
        assert!(pool_v2.order_if_loaded().is_none());
        assert_eq!(pool_v2.order_bytes(), 0);

        let v1_opts = turn_table::StreamOptions {
            format: turn_table::TtFormat::V1,
            ..turn_table::StreamOptions::default()
        };
        turn_table::customize_to_file_with_options(&tt_path, &g, &h, &id, &tt_prof, &v1_opts, &serde_json::json!({}), &|| false)
            .unwrap()
            .unwrap();
        let pool_v1 = Pool::load(&hier, &g).unwrap();
        assert_eq!(pool_v1.order_if_loaded().map(<[u32]>::len), Some(h.n_states()));
        assert!(pool_v1.order_bytes() >= h.n_states() * 4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruned_and_missing_pruned_metadata_fall_back_to_vertex_blend() {
        use serde_json::json;

        let g = mixed_town(0x51de_9876, 10);
        let j = Junctions::of(&g);
        let ord = junction_order(&j, &OrderParams { leaf: 4, ..Default::default() });
        let h = junction_hierarchy(&j, &ord).unwrap();
        let (down, id) = (h.down(), h.id());

        let safer = Params::builtin("safer", None).unwrap();
        let safer_1600 = Params {
            distance_influence: 1600.0,
            ..safer.clone()
        };
        let safer_800 = Params {
            distance_influence: 800.0,
            ..safer.clone()
        };

        // 1. One endpoint customized with `prune = true`: must fall back to vertex-level blend.
        let dir_pruned = std::env::temp_dir().join(format!("sidewinder-mix2-pruned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_pruned);
        std::fs::create_dir_all(&dir_pruned).unwrap();
        let hier_pruned = dir_pruned.join("town.swmap.hier");
        h.write(&hier_pruned, &json!({"graph": stamp_of(&g)})).unwrap();

        let p_lo = weights::Profile::of(&g, "safer", &safer);
        let p_hi = weights::Profile::of(&g, "safer-at-1600", &safer_1600);
        let c_lo = weights::customize_with(&g, &h, &down, &p_lo, true, &|| false).unwrap();
        assert!(c_lo.counts.pruned > 0, "expected pruned arcs on 10x10 town");
        let c_hi = weights::customize_with(&g, &h, &down, &p_hi, false, &|| false).unwrap();
        assert_eq!(c_hi.counts.pruned, 0);
        weights::write(&weights::path_for(&hier_pruned, &p_lo), &g, &id, &p_lo, &c_lo, &json!({})).unwrap();
        weights::write(&weights::path_for(&hier_pruned, &p_hi), &g, &id, &p_hi, &c_hi, &json!({})).unwrap();

        let pool_pruned = Pool::load(&hier_pruned, &g).unwrap();
        assert!(pool_pruned.profiles.iter().find(|x| x.name == "safer").unwrap().pruned);
        assert!(!pool_pruned.profiles.iter().find(|x| x.name == "safer-at-1600").unwrap().pruned);
        let est = pool_pruned.potential_for(&g, &safer_800).unwrap();
        assert!(!est.potentials.is_mix2(), "pruned endpoint must NOT use Mix2");
        assert!(est.blend.is_some(), "pruned endpoint must fall back to vertex blend");
        assert!(est.is_blended());
        assert_eq!(est.looseness(), 1.0);

        // Verify fallback vertex blend stays exact against Dijkstra.
        let mut search = Search::new(&g);
        let src = snap_at(&g, 0, 0.25);
        let dst = snap_at(&g, (g.n_edges() - 1) as u32, 0.75);
        let mut plain = Metric::lazy(&g, safer_800.clone());
        plain.min_per_m = 0.0;
        let guided = Metric::lazy(&g, safer_800.clone()).with_potential(Some(est));
        let r_plain = search.route(&g, &plain, &src, &dst).unwrap();
        let r_guided = search.route(&g, &guided, &src, &dst).unwrap();
        assert!((r_plain.weight - r_guided.weight).abs() <= r_plain.weight * 1e-4 + 1e-3);

        // 2. Missing `counts.pruned` metadata must fail closed (`pruned == true`).
        let dir_missing = std::env::temp_dir().join(format!("sidewinder-mix2-missing-pruned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_missing);
        std::fs::create_dir_all(&dir_missing).unwrap();
        let hier_missing = dir_missing.join("town.swmap.hier");
        h.write(&hier_missing, &json!({"graph": stamp_of(&g)})).unwrap();
        let c_lo_unpruned = weights::customize(&g, &h, &down, &p_lo);
        weights::write(&weights::path_for(&hier_missing, &p_hi), &g, &id, &p_hi, &c_hi, &json!({})).unwrap();
        let meta_no_pruned = json!({
            "format": weights::FORMAT,
            "profile": "safer",
            "key": p_lo.key(),
            "key_hash": p_lo.key_hash(),
            "stamp": weights::stamp_for_profile(&g, &id, false),
            "rider_ends": {"rules": crate::rider_ends::RULES},
            "encoding": "u16",
            "arcs": c_lo_unpruned.up.len(),
            "counts": {"none": c_lo_unpruned.counts.none, "saturated": c_lo_unpruned.counts.saturated},
        });
        let meta_bytes = serde_json::to_vec(&meta_no_pruned).unwrap();
        crate::sections::write_atomic(
            &weights::path_for(&hier_missing, &p_lo),
            weights::MAGIC,
            &[
                ("graph_id", &g.graph_id),
                ("up", bytemuck::cast_slice(&c_lo_unpruned.up)),
                ("down", bytemuck::cast_slice(&c_lo_unpruned.down)),
                ("meta", &meta_bytes),
            ],
        )
        .unwrap();

        let pool_missing = Pool::load(&hier_missing, &g).unwrap();
        assert!(
            pool_missing.profiles.iter().find(|x| x.name == "safer").unwrap().pruned,
            "missing counts.pruned must fail closed"
        );
        let est_missing = pool_missing.potential_for(&g, &safer_800).unwrap();
        assert!(!est_missing.potentials.is_mix2());
        assert!(est_missing.blend.is_some());

        let _ = std::fs::remove_dir_all(&dir_pruned);
        let _ = std::fs::remove_dir_all(&dir_missing);
    }

    #[test]
    fn custom_profiles_blend_with_mix2_and_pool_which_identifies_lower() {
        let g = mixed_town(0x51de_4321, 10);
        let safer = Params::builtin("safer", None).unwrap();
        let safer_1600 = Params {
            distance_influence: 1600.0,
            ..safer.clone()
        };
        let custom_busy_200 = Params {
            custom: true,
            busy_factor: 0.5,
            ..safer.clone()
        };
        let custom_busy_800 = Params {
            distance_influence: 800.0,
            ..custom_busy_200.clone()
        };
        let dir = std::env::temp_dir().join(format!("sidewinder-mix2-custom-{}", std::process::id()));
        let pool = build_pool(
            &g,
            &dir,
            &[
                ("safer", safer.clone()),
                ("safer-at-1600", safer_1600),
                ("custom-busy-200", custom_busy_200.clone()),
                ("custom-busy-800", custom_busy_800),
            ],
        );

        // 1. Custom profile differing from built-in safer ONLY in distance_influence blends via Mix2.
        let custom_di_only = Params {
            custom: true,
            distance_influence: 800.0,
            ..safer.clone()
        };
        let (est_di, sec_di) = pool.potentials_for(&g, &custom_di_only).unwrap();
        assert!(est_di.potentials.is_mix2());
        assert!(est_di.blend.is_none());
        assert!(sec_di.is_none());
        assert_eq!(pool.which(&g, &custom_di_only), Some(("safer", 1.0, 0.0)));

        // 2. Custom profile with custom busy_factor blends between its two matching endpoints.
        let custom_busy_400 = Params {
            distance_influence: 400.0,
            ..custom_busy_200.clone()
        };
        let (est_busy, sec_busy) = pool.potentials_for(&g, &custom_busy_400).unwrap();
        assert!(est_busy.potentials.is_mix2());
        assert!(est_busy.blend.is_none());
        assert!(sec_busy.is_none());
        assert_eq!(pool.which(&g, &custom_busy_400), Some(("custom-busy-200", 1.0, 0.0)));

        // Verify exact route match against plain Dijkstra.
        let mut search = Search::new(&g);
        let src = snap_at(&g, 0, 0.25);
        let dst = snap_at(&g, (g.n_edges() - 1) as u32, 0.75);
        let mut plain = Metric::lazy(&g, custom_busy_400.clone());
        plain.min_per_m = 0.0;
        let guided = Metric::lazy(&g, custom_busy_400).with_potential(Some(est_busy));
        let r_plain = search.route(&g, &plain, &src, &dst).unwrap();
        let r_guided = search.route(&g, &guided, &src, &dst).unwrap();
        assert!((r_plain.weight - r_guided.weight).abs() <= r_plain.weight * 1e-4 + 1e-3);

        // 3. Custom profile with incompatible busy_factor must NOT blend with 0.5 endpoints.
        let custom_other = Params {
            custom: true,
            busy_factor: 0.3,
            distance_influence: 400.0,
            ..safer.clone()
        };
        let (est_other, _) = pool.potentials_for(&g, &custom_other).unwrap();
        assert!(!est_other.is_blended());

        // 4. Mismatched `counts.none` (e.g., upper overflowed extra arcs to NO_WAY)
        // must fail closed and refuse blending.
        let mut pool_mismatch = build_pool(
            &g,
            &dir.join("mismatch"),
            &[
                ("safer", safer.clone()),
                (
                    "safer-at-1600",
                    Params {
                        distance_influence: 1600.0,
                        ..safer.clone()
                    },
                ),
            ],
        );
        pool_mismatch.profiles[1].none_arcs = pool_mismatch.profiles[0].none_arcs.map(|n| n + 1);
        let est_mm = pool_mismatch
            .potential_for(
                &g,
                &Params {
                    distance_influence: 800.0,
                    ..safer
                },
            )
            .unwrap();
        assert!(!est_mm.is_blended());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
